//! The Worktrees view of the Work pane: every checkout of every open project,
//! the main checkout first, with what is true of each and who works in it,
//! and the actions that open, create and delete them.
//!
//! The rows are the window's own project model, the one the sidebar reads, and
//! every action is the sidebar's, so deleting a worktree here passes the same
//! checks and dialog as anywhere else. Which panes work in each checkout is
//! derived by the application during its projection, and only while a Work
//! pane shows this view; [`State::refresh`] keeps the list of rows between
//! projects changing, so a frame builds only the rows it shows.
use std::{
    collections::{HashMap, hash_map},
    hash::{Hash, Hasher},
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use crate::{
    agent::Provider,
    candidates::{Candidate, CandidateId},
    candidates_ui::{PullRequestPicker, pull_request_filter_picker},
    design::{self, Tone, space},
    model::{CardId, ChannelId, ProjectId, ProjectKind, WorktreeId},
    settings::PullRequestFilter,
    sidebar::{
        AttentionState, ProjectCommand, RowDeletion, SidebarAction, SidebarEditor, SidebarProject,
        SidebarWorktree, WorktreeOperationPhase, WorktreeOperationRow, WorktreePullRequestState,
        navigation::{Activation, Current},
    },
    ui_controls::{
        Close, Icon, badge, icon_button, placeholder, pointer_moves_focus, popover, popover_item,
        search_toggle::{Event as SearchEvent, Ids as SearchIds, SearchToggle},
    },
    work_ui::Layout,
};

/// The search button the filter opens from, and returns to.
pub const FILTER_TOGGLE_ID: &str = "worktrees.filter.toggle";
/// The filter's field, while it is open.
pub const FILTER_ID: &str = "worktrees.filter";
/// The pull request filter's menu button.
pub const PULL_REQUESTS_CONTROL_ID: &str = "worktrees.pull-requests";
const FILTER: SearchIds = SearchIds {
    button: FILTER_TOGGLE_ID,
    field: FILTER_ID,
};

const MENU_WIDTH: f32 = 280.0;
/// A worktree row's height before it has been measured: name and facts, then
/// its path and the panes working in it.
const ROW_ESTIMATE: f32 = 58.0;
/// From a checkout row's edge to its glyph, and from a project heading's
/// edge to the project's glyph above them.
const ROW_INSET: f32 = design::list::INSET;

/// What an agent or terminal working in a checkout is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Working,
    /// Waiting on the user, for permission, an answer, a plan's review, or
    /// unnamed.
    Waiting(AttentionState),
    Idle,
    /// An agent launched in a terminal that has yet to report.
    Starting,
    /// A shell running no agent.
    Shell,
}

impl AgentState {
    fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting(AttentionState::Approval) => "waiting for your permission",
            Self::Waiting(AttentionState::Question) => "waiting for your answer",
            Self::Waiting(AttentionState::Plan) => "waiting for you to review a plan",
            Self::Waiting(_) => "waiting for you",
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Shell => "terminal",
        }
    }
}

impl AgentState {
    /// Where a session sorts: what needs the user, then what is running.
    fn rank(self) -> u8 {
        match self {
            Self::Waiting(_) => 0,
            Self::Working => 1,
            Self::Starting => 2,
            Self::Idle => 3,
            Self::Shell => 4,
        }
    }

    fn active(self) -> bool {
        matches!(self, Self::Waiting(_) | Self::Working | Self::Starting)
    }
}

/// An open chat or terminal running in a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub card: CardId,
    pub title: String,
    pub provider: Option<Provider>,
    pub state: AgentState,
    /// The channel holding the pane.
    pub channel: Option<AgentChannel>,
    /// How recently the user was in the pane, most recent first, or `None`
    /// for a pane they have not been in.
    pub last_used: Option<usize>,
    /// The pane's place among the window's tabs.
    pub position: usize,
}

/// The channel holding a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentChannel {
    pub id: ChannelId,
    /// The rank the registry gave the channel when it was created: a newer
    /// channel's is larger.
    pub ordinal: u32,
}

/// The open panes working in each checkout, by project and worktree.
pub type Agents = HashMap<(ProjectId, WorktreeId), Vec<Agent>>;

/// How many sessions a checkout lists before the rest fold behind a
/// disclosure, unless more than that are working or waiting.
const SHOWN_SESSIONS: usize = 6;
/// How many working or waiting sessions a checkout lists before folding the
/// rest too.
const SHOWN_ACTIVE_SESSIONS: usize = 12;
/// A session's width, the same for every one so titles cut at the same
/// length and the list reads as columns.
const SESSION_WIDTH: f32 = 248.0;

/// A checkout's control that shows its other sessions or folds them, which
/// is the same control either way for the keyboard.
fn disclosure_id(row: (ProjectId, WorktreeId)) -> widget::Id {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    row.hash(&mut hasher);
    widget::Id::new(format!("worktrees.{:016x}.sessions", hasher.finish()))
}

/// What a checkout lists: the panes of a channel in it whose tabs read the
/// same, such as a chat and the one continuing it under the channel's name,
/// or a pane of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Session {
    /// The pane pressing it goes to: the one that most needs the user, then
    /// the one they were last in.
    lead: CardId,
    /// The title its panes' tabs show.
    title: String,
    provider: Option<Provider>,
    state: AgentState,
    panes: usize,
}

/// Where a pane sorts among a checkout's: what needs the user, then what is
/// running, then what they were in most recently, then the newest channels,
/// then panes of no channel in tab order.
fn agent_order(agent: &Agent) -> impl Ord {
    (
        agent.state.rank(),
        agent.last_used.unwrap_or(usize::MAX),
        std::cmp::Reverse(agent.channel.map(|channel| channel.ordinal)),
        agent.position,
        agent.card,
    )
}

/// A checkout's panes as the sessions it lists, in the order it lists them.
/// A channel's panes whose tabs read the same are one session, led by the
/// one of them that sorts first: a chat opened to go on with a channel takes
/// the channel's name, as the first one did, and is not listed twice. A pane
/// with a title of its own is listed under it, so a session reads as the tab
/// it goes to.
fn sessions(agents: &[Agent]) -> Vec<Session> {
    let mut sorted: Vec<&Agent> = agents.iter().collect();
    sorted.sort_by_cached_key(|agent| agent_order(agent));
    let mut sessions: Vec<Session> = Vec::new();
    let mut alike: HashMap<(ChannelId, &str), usize> = HashMap::new();
    for agent in sorted {
        if let Some(channel) = agent.channel {
            match alike.entry((channel.id, agent.title.as_str())) {
                hash_map::Entry::Occupied(index) => {
                    sessions[*index.get()].panes += 1;
                    continue;
                }
                hash_map::Entry::Vacant(slot) => {
                    slot.insert(sessions.len());
                }
            }
        }
        sessions.push(Session {
            lead: agent.card,
            title: agent.title.clone(),
            provider: agent.provider,
            state: agent.state,
            panes: 1,
        });
    }
    sessions
}

/// How many of `sessions` a folded checkout lists: a few, or every working
/// and waiting one up to a bound, and all of them when only one more would
/// fold.
fn shown_sessions(sessions: &[Session]) -> usize {
    let active = sessions
        .iter()
        .take_while(|session| session.state.active())
        .count();
    let shown = active.clamp(SHOWN_SESSIONS, SHOWN_ACTIVE_SESSIONS);
    if sessions.len() <= shown + 1 {
        sessions.len()
    } else {
        shown
    }
}

/// Whose actions menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Menu {
    Project(ProjectId),
    Worktree(ProjectId, WorktreeId),
}

impl Menu {
    /// One of this row's controls, by `role`, for focus to return to.
    fn control_id(self, role: &str) -> widget::Id {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        widget::Id::new(format!("worktrees.{:016x}.{role}", hasher.finish()))
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// The filter; [`SearchEvent::Open`] is also Find in pane.
    Filter(SearchEvent),
    /// Opens a row's actions from its actions control, or closes them.
    Menu(Option<Menu>),
    /// Opens a row's actions from a right click on the row itself.
    RowMenu(Menu),
    /// Escape closed the open menu: focus goes back to what opened it.
    Dismiss(widget::Id),
    /// Shows one of the board's layouts in the pane instead.
    Layout(Layout),
    /// One of the sidebar's own project and worktree actions.
    Sidebar(SidebarAction),
    /// Goes to an open pane, in whichever channel holds it.
    FocusPane(CardId),
    /// Opens or closes the pull request filter's menu.
    PullRequestMenu(bool),
    /// Lists only the checkouts with, or without, a pull request.
    PullRequests(PullRequestFilter),
    /// Opens the page of the candidate filed from a checkout.
    OpenCandidate(CandidateId),
    /// Lists every session working in a checkout, or only the first few.
    ShowAllSessions {
        row: (ProjectId, WorktreeId),
        all: bool,
    },
}

impl Action {
    /// Whether this only closes the open menu, which nothing ever needs to
    /// refuse.
    pub fn closes_menu(&self) -> bool {
        matches!(
            self,
            Self::Menu(None) | Self::Dismiss(_) | Self::PullRequestMenu(false)
        )
    }
}

/// What only the application can do for this view.
#[derive(Debug, Clone)]
pub enum Effect {
    /// Put the keyboard on this control.
    Focus(widget::Id),
    /// Hand the keyboard back to this control, which opened a popover just
    /// dismissed, as [`crate::ui_controls::return_focus`] does.
    ReturnFocus(widget::Id),
    Layout(Layout),
    Sidebar(SidebarAction),
    FocusPane(CardId),
    /// Remember the pull request filter, which the Candidates view shares.
    SavePullRequestFilter(PullRequestFilter),
    OpenCandidate(CandidateId),
}

/// One line of the list, by position in the project model and by identity,
/// so a line whose project or worktree moved since is skipped rather than
/// drawn as another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Project {
        project: usize,
        id: ProjectId,
    },
    Operation {
        project: usize,
        id: ProjectId,
        operation: usize,
        operation_id: crate::model::OperationId,
    },
    Worktree {
        project: usize,
        id: ProjectId,
        worktree: usize,
        worktree_id: WorktreeId,
    },
    /// A folder project's root, the one place in it to open.
    Folder {
        project: usize,
        id: ProjectId,
    },
    /// A Git project with no checkout to list yet, or a project that could
    /// not be read.
    Empty {
        project: usize,
        id: ProjectId,
    },
}

impl Entry {
    fn key(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match self {
            Self::Project { id, .. } => (0u8, id).hash(&mut hasher),
            // By identity: the creation after a finished one must not inherit
            // its key, and with it its measured height.
            Self::Operation {
                id, operation_id, ..
            } => (1u8, id, operation_id).hash(&mut hasher),
            Self::Worktree {
                id, worktree_id, ..
            } => (2u8, id, worktree_id).hash(&mut hasher),
            Self::Empty { id, .. } => (3u8, id).hash(&mut hasher),
            Self::Folder { id, .. } => (4u8, id).hash(&mut hasher),
        }
        hasher.finish()
    }
}

#[derive(Debug, Default)]
pub struct State {
    filter: SearchToggle,
    menu: Option<Menu>,
    /// Whether the open menu opened from a right click on its row, rather
    /// than from the row's actions control.
    menu_from_row: bool,
    /// Whether the window does not offer candidates, so the view neither
    /// switches to them nor mentions them.
    hides_candidates: bool,
    entries: Vec<Entry>,
    /// The projects revision, query and pull request filter the entries
    /// were listed from.
    listed: Option<(u64, String, PullRequestFilter)>,
    pull_requests: PullRequestFilter,
    pull_request_menu: bool,
    /// The open candidate filed from each checkout, by its path.
    candidates: HashMap<std::path::PathBuf, std::sync::Arc<Candidate>>,
    agents: Agents,
    /// What each checkout lists, derived from `agents` when they change, so
    /// a frame only draws it.
    sessions: HashMap<(ProjectId, WorktreeId), Vec<Session>>,
    /// The checkouts listing every session, not only the first few.
    expanded: std::collections::HashSet<(ProjectId, WorktreeId)>,
    /// The checkout each listed pane works in, for finding the current one.
    homes: HashMap<CardId, (ProjectId, WorktreeId)>,
}

impl State {
    /// The control `menu` returns the keyboard to when dismissed: the row
    /// a right click opened it on, or the row's actions control.
    fn menu_opener(&self, menu: Menu) -> widget::Id {
        menu.control_id(if self.menu_from_row && self.menu == Some(menu) {
            "open"
        } else {
            "actions"
        })
    }

    /// Whether the filter shows as a field rather than its button.
    pub fn filter_shown(&self) -> bool {
        self.filter.shown()
    }

    /// Folds an empty filter whose field went away with the pane's view,
    /// and with it the blur that would have folded it.
    pub fn fold_filter(&mut self) {
        self.filter.fold();
    }

    /// Whether the window offers candidates, which the view switches to and
    /// says its filter is shared with.
    pub fn offer_candidates(&mut self, offered: bool) {
        self.hides_candidates = !offered;
    }

    /// Forgets the view when the pane closes, its filter with it, as the
    /// board forgets its own.
    pub fn reset(&mut self) {
        self.filter = SearchToggle::default();
        self.menu = None;
        self.pull_request_menu = false;
        self.entries.clear();
        self.listed = None;
        self.agents.clear();
        self.sessions.clear();
        self.expanded.clear();
        self.homes.clear();
    }

    /// Lists the rows again if the projects or the query changed since.
    pub fn refresh(&mut self, revision: u64, projects: &[SidebarProject]) {
        if self.listed.as_ref().is_some_and(|(listed, query, filter)| {
            *listed == revision && *query == self.filter.query() && *filter == self.pull_requests
        }) {
            return;
        }
        self.entries = list(projects, self.filter.query(), self.pull_requests);
        self.listed = Some((revision, self.filter.query().to_owned(), self.pull_requests));
        if self.menu.is_some_and(|menu| !self.lists(menu)) {
            self.menu = None;
        }
    }

    /// Renames the listed panes whose titles changed since they were
    /// listed, without deriving who works where again.
    pub fn retitle(&mut self, mut title: impl FnMut(CardId) -> Option<String>) {
        for (row, agents) in &mut self.agents {
            let mut renamed = false;
            for agent in agents.iter_mut() {
                if let Some(title) = title(agent.card)
                    && title != agent.title
                {
                    agent.title = title;
                    renamed = true;
                }
            }
            if renamed {
                self.sessions.insert(*row, sessions(agents));
            }
        }
    }

    /// The persisted pull request filter, as the settings hold it.
    pub fn set_pull_request_filter(&mut self, filter: PullRequestFilter) {
        self.pull_requests = filter;
    }

    pub fn pull_request_filter(&self) -> PullRequestFilter {
        self.pull_requests
    }

    /// The open candidates filed from checkouts, which their rows link to.
    pub fn set_candidates(
        &mut self,
        candidates: HashMap<std::path::PathBuf, std::sync::Arc<Candidate>>,
    ) {
        self.candidates = candidates;
    }

    /// Replaces who works in each checkout, when it changed.
    pub fn set_agents(&mut self, agents: Agents) {
        if self.agents != agents {
            self.homes.clear();
            for (row, listed) in &agents {
                for agent in listed {
                    // A directory two projects share lists under both; the
                    // first is as current as the other.
                    self.homes.entry(agent.card).or_insert(*row);
                }
            }
            self.sessions = agents
                .iter()
                .map(|(row, agents)| (*row, sessions(agents)))
                .collect();
            // A checkout that no longer folds forgets it was unfolded, so
            // it folds again when it grows.
            self.expanded.retain(|row| {
                self.sessions
                    .get(row)
                    .is_some_and(|sessions| shown_sessions(sessions) < sessions.len())
            });
            self.agents = agents;
        }
    }

    /// The checkout the user is working in: that of the most recently
    /// focused pane listed here. The view itself is focused while it is
    /// used, so the pane in focus alone would never name one.
    pub fn current(
        &self,
        recent: impl IntoIterator<Item = CardId>,
    ) -> Option<(ProjectId, WorktreeId)> {
        recent
            .into_iter()
            .find_map(|card| self.homes.get(&card).copied())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn agents(&self) -> &Agents {
        &self.agents
    }

    fn lists(&self, menu: Menu) -> bool {
        self.entries.iter().any(|entry| match (entry, menu) {
            (Entry::Project { id, .. }, Menu::Project(project)) => *id == project,
            (
                Entry::Worktree {
                    id, worktree_id, ..
                },
                Menu::Worktree(project, worktree),
            ) => *id == project && *worktree_id == worktree,
            _ => false,
        })
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Filter(event) => {
                // Opening or typing in the filter takes over from a row's
                // menu. Leaving the field does not: a press anywhere outside
                // it blurs it, including one inside the open menu.
                if matches!(event, SearchEvent::Open | SearchEvent::Input(_)) {
                    self.menu = None;
                }
                // Listed again by the next projection, which follows this
                // update, if the query changed.
                self.filter.update(event, FILTER).map(Effect::Focus)
            }
            Action::Menu(menu) => {
                self.menu = menu;
                self.menu_from_row = false;
                None
            }
            Action::RowMenu(menu) => {
                self.menu = Some(menu);
                self.menu_from_row = true;
                None
            }
            // A dismissal queued behind another close moves nothing.
            Action::Dismiss(opener) => self.menu.take().map(|_| Effect::ReturnFocus(opener)),
            // The application folds the filter as the board replaces it.
            Action::Layout(layout) => Some(Effect::Layout(layout)),
            Action::Sidebar(action) => {
                self.menu = None;
                Some(Effect::Sidebar(action))
            }
            Action::FocusPane(card) => Some(Effect::FocusPane(card)),
            Action::PullRequestMenu(open) => {
                self.pull_request_menu = open;
                if open {
                    self.menu = None;
                }
                None
            }
            Action::PullRequests(filter) => {
                self.pull_request_menu = false;
                // Listed again by the next projection, which follows this
                // update.
                (self.pull_requests != filter).then(|| {
                    self.pull_requests = filter;
                    Effect::SavePullRequestFilter(filter)
                })
            }
            Action::OpenCandidate(id) => Some(Effect::OpenCandidate(id)),
            Action::ShowAllSessions { row, all } => {
                if all {
                    self.expanded.insert(row);
                } else {
                    self.expanded.remove(&row);
                }
                // The control that replaces the pressed one keeps the
                // keyboard.
                Some(Effect::Focus(disclosure_id(row)))
            }
        }
    }

    pub fn view<'a>(
        &'a self,
        projects: &'a [SidebarProject],
        editors: &'a [SidebarEditor],
        device: Option<&'a str>,
        current: Option<(ProjectId, WorktreeId)>,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let view = View {
            state: self,
            projects,
            editors,
            device,
            current,
            modal_open,
            shortcuts,
        };
        widget::column::with_children(vec![view.header(), design::horizontal_rule(), view.body()])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

/// Every project's lines in sidebar order: its heading, its main checkout, the
/// creations under way, then its other checkouts, newest first. A query keeps
/// the checkouts and creations it finds, best match first, and every line of a
/// project whose name it finds.
///
/// `pull_requests` keeps only the checkouts with, or without, a pull request.
/// A project's main checkout stays whichever it chose: it is where the project
/// is opened, not work to triage.
fn list(projects: &[SidebarProject], query: &str, pull_requests: PullRequestFilter) -> Vec<Entry> {
    /// Where a line sits among its project's lines of the same rank.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Slot {
        Main,
        Creation,
        Worktree,
    }
    let folded = crate::sidebar::fold_query(query);
    let mut entries = Vec::new();
    for (project, entity) in projects.iter().enumerate() {
        let id = entity.id;
        let whole = folded.is_empty() || entity.matches(&folded);
        // Each line with how well the query finds it: `None` when the
        // project is listed whole, so the slots alone order it.
        let mut lines = Vec::new();
        for (worktree, row) in entity.worktrees.iter().enumerate() {
            let rank = if whole {
                None
            } else if let Some(rank) = row.search_rank(&folded) {
                Some(rank)
            } else {
                continue;
            };
            let slot = if entity.is_primary_worktree(&row.path) {
                Slot::Main
            } else {
                Slot::Worktree
            };
            if slot == Slot::Worktree && !pull_requests.admits(row.pull_request().is_some()) {
                continue;
            }
            let entry = Entry::Worktree {
                project,
                id,
                worktree,
                worktree_id: row.id,
            };
            lines.push((
                (rank, slot, std::cmp::Reverse(row.created_at_unix_ms)),
                entry,
            ));
        }
        // A creation is found by the name its worktree will have, as a
        // worktree is.
        for (operation, row) in entity.operations.iter().enumerate() {
            let rank = if whole {
                None
            } else if let Some(rank) =
                crate::search_match::score(&crate::sidebar::fold_query(&row.label), &folded)
            {
                Some(rank)
            } else {
                continue;
            };
            let entry = Entry::Operation {
                project,
                id,
                operation,
                operation_id: row.id,
            };
            lines.push(((rank, Slot::Creation, std::cmp::Reverse(None)), entry));
        }
        if !whole && lines.is_empty() {
            continue;
        }
        entries.push(Entry::Project { project, id });
        if lines.is_empty() {
            // A folder that cannot be read says why, as a Git project does,
            // rather than offering to open what is not there.
            entries.push(
                if entity.kind == ProjectKind::Folder && entity.unreachable.is_none() {
                    Entry::Folder { project, id }
                } else {
                    Entry::Empty { project, id }
                },
            );
            continue;
        }
        // Stable, so creations keep the order they were started in.
        lines.sort_by_key(|(key, _)| *key);
        entries.extend(lines.into_iter().map(|(_, entry)| entry));
    }
    entries
}

/// What a screen reader announces for a checkout row: where pressing it goes,
/// then what the row shows beside its name.
fn row_name(
    worktree: &SidebarWorktree,
    primary: bool,
    current: bool,
    indicators: &crate::sidebar::WorktreeIndicators<'_>,
    panes: usize,
) -> String {
    let mut name = match &worktree.deletion {
        // Pressing a row being deleted goes nowhere.
        Some(RowDeletion::Deleting) => format!("{}, deleting", worktree.label()),
        Some(RowDeletion::Failed { .. }) => format!("Open {}, delete failed", worktree.label()),
        None => format!("Open {}", worktree.label()),
    };
    if primary {
        name.push_str(", main checkout");
    }
    if current {
        name.push_str(", current");
    }
    if let Some(dirty) = &worktree.dirty
        && dirty.conflicted > 0
    {
        name.push_str(&format!(", {} conflicted", dirty.conflicted));
    }
    if let Some(dirty) = indicators.dirty {
        name.push_str(", ");
        name.push_str(dirty);
    }
    if let Some(pr) = indicators.pull_request {
        name.push_str(&format!(", pull request #{}", pr.number));
        if let Some(state) = pr.shown_state() {
            name.push_str(&format!(" {}", state.label().to_lowercase()));
        } else if pr.state_lapsed() {
            name.push_str(", ");
            name.push_str(&pr.state_words());
        }
        if pr.review_requested() {
            name.push_str(", review requested");
        }
    }
    push_panes(&mut name, panes);
    name
}

/// How many panes are open in a checkout, for its accessible name: every one,
/// idle ones too, as the heading's counts are the ones that say who is
/// working.
fn push_panes(name: &mut String, panes: usize) {
    match panes {
        0 => {}
        1 => name.push_str(", 1 pane open in it"),
        panes => name.push_str(&format!(", {panes} panes open in it")),
    }
}

#[derive(Clone, Copy)]
struct View<'a> {
    state: &'a State,
    projects: &'a [SidebarProject],
    editors: &'a [SidebarEditor],
    /// The device whose projects these are, or `None` for this computer.
    /// Its menus offer only what runs there, as the sidebar's do.
    device: Option<&'a str>,
    /// The checkout of the pane the user was last in.
    current: Option<(ProjectId, WorktreeId)>,
    modal_open: bool,
    /// For the chord of opening a project, which the sidebar binds.
    shortcuts: &'a crate::settings::KeyboardShortcuts,
}

impl<'a> View<'a> {
    fn project(&self, index: usize, id: ProjectId) -> Option<&'a SidebarProject> {
        self.projects.get(index).filter(|project| project.id == id)
    }

    /// `action`, unless a dialog holds the window.
    fn gated(&self, action: Action) -> Option<Action> {
        (!self.modal_open).then_some(action)
    }

    fn sidebar(&self, action: SidebarAction) -> Option<Action> {
        self.gated(Action::Sidebar(action))
    }

    fn header(&self) -> Element<'a, Action> {
        // The filter rests as a button beside the title, as the board's
        // does, and opens in place up to a few words wide.
        let filter = self.state.filter.view(
            FILTER,
            "Filter worktrees",
            !self.modal_open,
            self.shortcuts,
            Action::Filter,
        );
        let pull_requests = pull_request_filter_picker(
            PULL_REQUESTS_CONTROL_ID,
            self.state.pull_requests,
            self.state.pull_request_menu,
            self.modal_open,
            (!self.state.hides_candidates).then_some("Candidates are filtered the same way"),
            PullRequestPicker {
                toggle: Action::PullRequestMenu,
                choose: Action::PullRequests,
                dismiss: Action::Dismiss,
            },
        );
        // In a pane beside a chat, the controls that do not fit wrap
        // beneath the title rather than run past the pane's edge.
        let toolbar = crate::ui_controls::pane_toolbar(design::title("Worktrees"))
            .push_flexible(filter, crate::ui_controls::search_toggle::MIN_WIDTH)
            .push(pull_requests)
            .push(
                crate::work_ui::layout_switch(Layout::Worktrees, !self.state.hides_candidates).map(
                    |action| match action {
                        crate::work_ui::Action::Layout(layout) => Action::Layout(layout),
                        // The switch sends nothing else.
                        _ => Action::Layout(Layout::Worktrees),
                    },
                ),
            )
            // An icon beside the layout switch, as the board's own controls
            // are: a labelled button wrapped onto two lines in a pane beside
            // a chat.
            .push(
                icon_button(Icon::OpenFolder, "Open project…")
                    .shortcut(
                        crate::workspace_widget::GlobalShortcut::OpenProject,
                        self.shortcuts,
                    )
                    .on_press_maybe(self.sidebar(SidebarAction::OpenRepositoryPicker)),
            )
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        widget::container(toolbar)
            .padding(Padding::from([space::S, space::L]))
            .width(Length::Fill)
            .into()
    }

    fn body(&self) -> Element<'a, Action> {
        if self.projects.is_empty() {
            return placeholder("No projects are open")
                .icon(Icon::Worktree.handle())
                .detail("Open a Git project and its checkouts appear here.")
                .into();
        }
        let entries = &self.state.entries;
        if entries.is_empty() {
            return placeholder("No worktrees match")
                .icon(Icon::Search.handle())
                .detail(format!(
                    "No project, branch or pull request mentions “{}”.",
                    self.state.filter.query().trim()
                ))
                .into();
        }
        let keys = entries.iter().map(Entry::key).collect();
        let open = self.state.menu.and_then(|menu| {
            entries
                .iter()
                .find(|entry| match (entry, menu) {
                    (Entry::Project { id, .. }, Menu::Project(project)) => *id == project,
                    (
                        Entry::Worktree {
                            id, worktree_id, ..
                        },
                        Menu::Worktree(project, worktree),
                    ) => *id == project && *worktree_id == worktree,
                    _ => false,
                })
                .map(Entry::key)
        });
        let view = *self;
        crate::interaction::overflow_fade_y(
            crate::ui_controls::keep_in_place(
                widget::scrollable(
                    widget::container(
                        crate::ui_controls::culled_column(keys, move |index| {
                            view.entry(entries[index], index == 0)
                        })
                        .spacing(space::XS)
                        .estimate(ROW_ESTIMATE)
                        .keep_built(open),
                    )
                    .padding(design::with_vertical_rail(Padding::from([
                        space::S,
                        space::L,
                    ]))),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
            ),
            design::base,
        )
    }

    fn entry(&self, entry: Entry, first: bool) -> Element<'a, Action> {
        let skipped = || widget::Space::new().height(0).into();
        match entry {
            Entry::Project { project, id } => self
                .project(project, id)
                .map_or_else(skipped, |project| self.project_heading(project, first)),
            Entry::Operation {
                project,
                id,
                operation,
                operation_id,
            } => self
                .project(project, id)
                .and_then(|project| project.operations.get(operation))
                .filter(|operation| operation.id == operation_id)
                .map_or_else(skipped, |operation| self.operation(operation)),
            Entry::Worktree {
                project,
                id,
                worktree,
                worktree_id,
            } => self
                .project(project, id)
                .and_then(|project| {
                    let worktree = project
                        .worktrees
                        .get(worktree)
                        .filter(|row| row.id == worktree_id)?;
                    Some(self.worktree(project, worktree))
                })
                .unwrap_or_else(skipped),
            Entry::Folder { project, id } => self
                .project(project, id)
                .map_or_else(skipped, |project| self.folder(project)),
            Entry::Empty { project, id } => self.project(project, id).map_or_else(skipped, |p| {
                // On the name column, under the project's name.
                widget::container(
                    design::caption(match p.stand_in() {
                        Some(crate::sidebar::StandIn::Unreadable(reason)) => {
                            format!("This project could not be read: {reason}")
                        }
                        Some(crate::sidebar::StandIn::Waiting(device)) => {
                            format!("This project loads once {device} is back.")
                        }
                        None if p.reloading => "Reading checkouts…".to_owned(),
                        None => "No checkouts listed yet.".to_owned(),
                    })
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill),
                )
                .padding(Padding::ZERO.left(ROW_INSET + design::list::TEXT_INDENT))
                .into()
            }),
        }
    }

    /// The project's name and path, how many worktrees it has and how many
    /// agents work in its checkouts, and its own actions.
    fn project_heading(&self, project: &'a SidebarProject, first: bool) -> Element<'a, Action> {
        // An avatar at the icon column's size, like the folder in its
        // place, so the name after it starts where the checkouts' names do.
        let icon = crate::ui_controls::icon_slot::<Action>(match &project.avatar {
            Some(handle) => Element::from(
                iced::widget::image(handle.clone())
                    .width(design::list::ICON)
                    .height(design::list::ICON),
            ),
            None => widget::icon(Icon::Folder.handle())
                .size(design::ROW_ICON_SIZE)
                .into(),
        });
        let (mut working, mut waiting) = (0, 0);
        for worktree in &project.worktrees {
            for agent in self
                .state
                .agents
                .get(&(project.id, worktree.id))
                .into_iter()
                .flatten()
            {
                match agent.state {
                    AgentState::Working => working += 1,
                    AgentState::Waiting(_) => waiting += 1,
                    _ => {}
                }
            }
        }
        let mut identity = vec![
            icon,
            design::heading(project.name.as_str())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            crate::ui_controls::fade_text(crate::ui_controls::display_path(project.folder()))
                .edge(crate::ui_controls::FadeEdge::Start)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
        ];
        if project.kind == ProjectKind::Git {
            identity.push(
                design::caption(worktree_count(project))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        // The project's words give way to its marks and actions: the path
        // fades out first, then the count and the name are cut at the
        // slot's end, so the menu and buttons keep their whole size at the
        // pane's edge however narrow the pane.
        let mut title = vec![
            widget::container(
                widget::row::with_children(identity)
                    .spacing(space::S)
                    .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .clip(true)
            .into(),
        ];
        if working > 0 {
            title.push(crate::interaction::tooltip(
                widget::row::with_children(vec![
                    crate::ui_controls::activity_spinner(12.0, design::activity_color),
                    design::caption(working.to_string()).into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center),
                format!("{working} working in this project's checkouts"),
            ));
        }
        if waiting > 0 {
            title.push(crate::interaction::tooltip(
                badge(
                    format!("{waiting} waiting"),
                    Tone::Themed(design::warning_color),
                ),
                "Agents waiting for you in this project's checkouts",
            ));
        }
        // Its pull requests open as a pane listing them, from which any can be
        // reviewed or checked out.
        // A project whose folder cannot be read offers no list of its work,
        // as the sidebar offers a retry instead.
        if project.lists_pull_requests() {
            // Requests for the user's review are counted on the way to
            // them: nothing else in the shell does once checkouts are
            // hidden.
            let reviews = project.reviews_requested();
            let label = match reviews {
                0 => format!("Pull requests in {}", project.name),
                1 => format!("Pull requests in {}, 1 needs your review", project.name),
                count => format!(
                    "Pull requests in {}, {count} need your review",
                    project.name
                ),
            };
            title.push(crate::ui_controls::counted(
                icon_button(Icon::PullRequest, label).on_press_maybe(self.sidebar(
                    SidebarAction::BrowsePullRequests {
                        project_id: project.id,
                    },
                )),
                reviews,
            ));
        }
        if project.kind == ProjectKind::Git {
            title.push(
                icon_button(Icon::WorktreeAdd, "New worktree…")
                    .on_press_maybe(self.sidebar(SidebarAction::NewWorktree {
                        project_id: project.id,
                        repository: project.repository.clone(),
                    }))
                    .into(),
            );
        }
        title.push(self.project_menu(project));
        widget::container(
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        // The project's glyph and name stand on its checkouts' glyph and
        // name columns, inside the rows' inset.
        .padding(Padding {
            top: if first { 0.0 } else { space::M },
            bottom: space::XXS,
            left: ROW_INSET,
            right: ROW_INSET,
        })
        .width(Length::Fill)
        .into()
    }

    fn project_menu(&self, project: &'a SidebarProject) -> Element<'a, Action> {
        let menu = Menu::Project(project.id);
        let open = self.state.menu == Some(menu);
        let anchor = icon_button(Icon::More, format!("{} actions", project.name))
            .compact()
            .id(menu.control_id("actions"))
            .selected(open)
            .on_press_maybe(self.gated(Action::Menu((!open).then_some(menu))));
        let content = (open && !self.modal_open).then(|| {
            let command = |command| {
                Action::Sidebar(SidebarAction::ProjectCommand {
                    project_id: project.id,
                    worktree_id: None,
                    command,
                })
            };
            let mut items: Vec<Element<'a, Action>> = vec![
                self.reveal_item(command(ProjectCommand::Reveal)),
                popover_item(
                    Icon::CopyPath.handle(),
                    "Copy path",
                    crate::ui_controls::display_path(project.folder()),
                    command(ProjectCommand::CopyPath),
                )
                .into(),
            ];
            items.extend(self.editor_items(command));
            if project.kind == ProjectKind::Git && project.github_ready {
                items.push(
                    popover_item(
                        Icon::Browser.handle(),
                        "Open repository on GitHub",
                        "In the browser",
                        command(ProjectCommand::RepositoryUrl),
                    )
                    .into(),
                );
            }
            items.push(design::horizontal_rule());
            items.push(
                popover_item(
                    Icon::Delete.handle(),
                    "Remove project…",
                    match self.device {
                        Some(device) => format!("Asks first; its files stay on {device}"),
                        None => "Asks first; its files stay on disk".to_owned(),
                    },
                    command(ProjectCommand::Remove),
                )
                .into(),
            );
            pointer_moves_focus(widget::column::with_children(items).width(MENU_WIDTH))
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            self.menu_close(menu),
        )
    }

    /// How a row's menu closes: Escape returns to what opened it, the row
    /// a right click opened it on or the row's actions control.
    fn menu_close(&self, menu: Menu) -> Close<Action> {
        Close::new(
            Action::Menu(None),
            self.state.menu_opener(menu),
            Action::Dismiss,
        )
    }

    /// Shows a checkout's folder: this computer's file manager, or a
    /// device's files in cagents.
    fn reveal_item(&self, action: Action) -> Element<'a, Action> {
        match self.device {
            Some(device) => popover_item(
                Icon::OpenFolder.handle(),
                format!("Browse files on {device}"),
                "In cagents",
                action,
            ),
            None => popover_item(
                Icon::OpenFolder.handle(),
                "Show in file manager",
                "Outside cagents",
                action,
            ),
        }
        .into()
    }

    /// Editors run on this computer, so a device's checkouts offer none.
    fn editor_items(
        &self,
        command: impl Fn(ProjectCommand) -> Action,
    ) -> impl Iterator<Item = Element<'a, Action>> {
        let editors = if self.device.is_some() {
            &[][..]
        } else {
            self.editors
        };
        editors.iter().map(move |editor| {
            popover_item(
                editor_icon(editor),
                editor.name.as_str(),
                "Open in this editor",
                command(ProjectCommand::OpenEditor(editor.id.clone())),
            )
            .into()
        })
    }

    /// A worktree being created, or whose creation stopped.
    fn operation(&self, operation: &'a WorktreeOperationRow) -> Element<'a, Action> {
        let failed = operation.phase == WorktreeOperationPhase::Failed;
        let glyph: Element<'a, Action> = if failed {
            // As the sidebar draws the same failed creation.
            crate::sidebar::toned_icon_sized(
                Icon::Error,
                crate::sidebar::BadgeTone::Danger,
                design::ROW_ICON_SIZE,
            )
        } else {
            widget::container(crate::ui_controls::activity_spinner(
                12.0,
                design::muted_color,
            ))
            .center(Length::Fixed(f32::from(design::ROW_ICON_SIZE)))
            .into()
        };
        let mut row = vec![
            glyph,
            widget::column::with_children(vec![
                design::body(operation.label.as_str())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                design::caption(operation.detail.as_str())
                    .class(cosmic::theme::Text::Custom(if failed {
                        design::warning_text
                    } else {
                        design::muted_text
                    }))
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
        ];
        let id = operation.id;
        if failed && operation.reopenable {
            row.push(
                crate::ui_controls::button::secondary("Edit…")
                    .on_press_maybe(self.sidebar(SidebarAction::EditWorktreeOperation(id)))
                    .into(),
            );
            row.push(
                crate::ui_controls::button::secondary("Retry")
                    .on_press_maybe(self.sidebar(SidebarAction::RetryWorktreeOperation(id)))
                    .into(),
            );
        }
        if operation.cancellable {
            row.push(
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe(self.sidebar(SidebarAction::CancelWorktreeOperation(id)))
                    .into(),
            );
        } else if failed {
            row.push(
                icon_button(Icon::Close, "Dismiss")
                    .on_press_maybe(self.sidebar(SidebarAction::DismissWorktreeOperation(id)))
                    .into(),
            );
        }
        widget::container(
            widget::row::with_children(row)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding([space::XS, space::S])
        .width(Length::Fill)
        .into()
    }

    /// A folder project's root, drawn as a checkout is: not a Git
    /// repository, it has no worktrees, so this is the one place in it to
    /// open, with the panes working there. Pressing it opens it.
    fn folder(&self, project: &'a SidebarProject) -> Element<'a, Action> {
        let row = project
            .folder_key()
            .map(|key| (key.project_id, key.worktree_id));
        let current = row.is_some() && self.current == row;
        let agents = row
            .and_then(|row| self.state.agents.get(&row))
            .map_or(&[][..], Vec::as_slice);
        let mut title = vec![
            widget::icon(Icon::Folder.handle())
                .size(design::ROW_ICON_SIZE)
                .into(),
            design::heading("Project folder")
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        if current {
            title.push(crate::interaction::tooltip(
                badge("Current", Tone::Themed(design::accent_color)),
                "The folder of the pane you were last in",
            ));
        }
        title.push(widget::Space::new().width(Length::Fill).into());
        let mut details = vec![
            design::caption("Not a Git repository, so it has no worktrees")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
        ];
        if let Some(sessions) = row.and_then(|row| self.sessions(row, "the project folder")) {
            details.push(sessions);
        }
        let lines = widget::column::with_children(vec![
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            widget::container(widget::column::with_children(details).spacing(space::XXS))
                .padding(Padding::ZERO.left(design::list::TEXT_INDENT))
                .into(),
        ])
        .spacing(space::XS);
        let mut name = format!("Open {}, project folder", project.name);
        if current {
            name.push_str(", current");
        }
        push_panes(&mut name, agents.len());
        let menu = Menu::Project(project.id);
        let selected = current || self.state.menu == Some(menu);
        let button = widget::button::custom(lines)
            .name(name)
            .id(menu.control_id("open"))
            .class(crate::work_ui::card_style(selected))
            .padding([space::XS + space::XXS, ROW_INSET])
            .width(Length::Fill)
            .on_press_maybe(self.sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Project(project),
            ))));
        let row = widget::mouse_area(button);
        if self.modal_open {
            row.into()
        } else {
            row.on_right_press(Action::RowMenu(menu)).into()
        }
    }

    /// A checkout: its name and the facts about it, then its path and the
    /// panes working in it. Pressing it opens it.
    fn worktree(
        &self,
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
    ) -> Element<'a, Action> {
        let primary = project.is_primary_worktree(&worktree.path);
        let deletion = worktree.deletion.as_ref();
        let deleting = deletion == Some(&RowDeletion::Deleting);
        let indicators = crate::sidebar::worktree_indicators(worktree);
        let glyph: Element<'a, Action> = if deleting {
            widget::container(crate::ui_controls::activity_spinner(
                12.0,
                design::muted_color,
            ))
            .center(Length::Fixed(f32::from(design::ROW_ICON_SIZE)))
            .into()
        } else if let Some(pr) = indicators.pull_request {
            // With no word beside it, the glyph says its state on hover.
            crate::interaction::tooltip(
                crate::ui_controls::pull_request_state_glyph(
                    pr.shown_state(),
                    design::ROW_ICON_SIZE,
                ),
                pr.state_words(),
            )
        } else {
            widget::icon(
                if primary {
                    Icon::Branch
                } else {
                    Icon::Worktree
                }
                .handle(),
            )
            .size(design::ROW_ICON_SIZE)
            .into()
        };
        let mut title = vec![
            glyph,
            design::heading(worktree.label())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        let current = self.current == Some((project.id, worktree.id));
        if primary {
            title.push(mark(Icon::Home, "Main checkout"));
        }
        if current {
            title.push(crate::interaction::tooltip(
                badge("Current", Tone::Themed(design::accent_color)),
                "The checkout of the pane you were last in",
            ));
        }
        if worktree.detached {
            title.push(mark(Icon::Info, "Detached HEAD"));
        }
        if worktree.locked {
            title.push(mark(Icon::Lock, "Locked worktree"));
        }
        title.push(match indicators.pull_request {
            Some(pr) => crate::ui_controls::fade_text(format!("#{} {}", pr.number, pr.title))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
            None => widget::Space::new().width(Length::Fill).into(),
        });
        title.extend(self.facts(worktree, &indicators));
        title.push(self.worktree_menu(project, worktree, primary));

        let mut second = vec![
            crate::ui_controls::fade_text(crate::ui_controls::display_path(&worktree.path))
                .edge(crate::ui_controls::FadeEdge::Start)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
        ];
        if let Some(candidate) = self.state.candidates.get(&worktree.path) {
            second.push(self.candidate(candidate));
        }
        match deletion {
            Some(RowDeletion::Deleting) => second.push(
                design::caption("Deleting…")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ),
            Some(RowDeletion::Failed { reason, can_keep }) => {
                second.push(crate::interaction::tooltip(
                    badge("Delete failed", Tone::Themed(design::destructive_color)),
                    reason.to_string(),
                ));
                second.push(
                    crate::ui_controls::button::secondary("Retry delete")
                        .on_press_maybe(self.sidebar(SidebarAction::RetryWorktreeDeletion {
                            project_id: project.id,
                            worktree_id: worktree.id,
                        }))
                        .into(),
                );
                if *can_keep {
                    second.push(
                        icon_button(
                            Icon::Close,
                            "Keep the worktree and dismiss the failed deletion",
                        )
                        .on_press_maybe(self.sidebar(SidebarAction::DismissWorktreeDeletion {
                            project_id: project.id,
                            worktree_id: worktree.id,
                        }))
                        .into(),
                    );
                }
            }
            None => {}
        }
        let mut details = vec![
            widget::row::with_children(second)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        // The panes get a line of their own, so a busy checkout's path keeps
        // its width instead of shrinking to its first characters.
        let agents = self
            .state
            .agents
            .get(&(project.id, worktree.id))
            .map_or(&[][..], Vec::as_slice);
        if let Some(sessions) = self.sessions((project.id, worktree.id), worktree.label()) {
            details.push(sessions);
        }
        let lines = widget::column::with_children(vec![
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            widget::container(widget::column::with_children(details).spacing(space::XXS))
                .padding(Padding::ZERO.left(design::list::TEXT_INDENT))
                .into(),
        ])
        .spacing(space::XS);
        let menu = Menu::Worktree(project.id, worktree.id);
        let selected = current || self.state.menu == Some(menu);
        // A worktree on its way out is not somewhere to go: opening it would
        // start sessions in a directory Git is about to remove.
        let open = (!deleting).then(|| {
            SidebarAction::ActivateRow(Activation::open(Current::Worktree(project, worktree)))
        });
        let button = widget::button::custom(lines)
            .name(row_name(
                worktree,
                primary,
                current,
                &indicators,
                agents.len(),
            ))
            .id(menu.control_id("open"))
            .class(crate::work_ui::card_style(selected))
            .padding([space::XS + space::XXS, ROW_INSET])
            .width(Length::Fill)
            .on_press_maybe(open.and_then(|open| self.sidebar(open)));
        let row = widget::mouse_area(button);
        if self.modal_open || deleting {
            row.into()
        } else {
            row.on_right_press(Action::RowMenu(menu)).into()
        }
    }

    /// What is true of the checkout now: its changes, conflicts, how far it
    /// is from its upstream, and its pull request's checks and review. Its
    /// pull request's state is the leading glyph's to say.
    fn facts(
        &self,
        worktree: &'a SidebarWorktree,
        indicators: &crate::sidebar::WorktreeIndicators<'a>,
    ) -> Vec<Element<'a, Action>> {
        // Changes and conflicts are glyphs that say their counts on hover, as
        // the Work board and a conversation's Work rows mark them.
        let mut facts = Vec::new();
        if let Some(dirty) = &worktree.dirty
            && dirty.conflicted > 0
        {
            facts.push(crate::interaction::tooltip(
                crate::sidebar::toned_icon_sized(
                    Icon::Warning,
                    crate::sidebar::BadgeTone::Danger,
                    design::COMPACT_ICON_SIZE,
                ),
                match dirty.conflicted {
                    1 => "1 conflicted file".to_owned(),
                    count => format!("{count} conflicted files"),
                },
            ));
        }
        if let Some(count) = indicators.dirty_count {
            let mut label = crate::ui_controls::uncommitted_label(count, "");
            if worktree.untracked_omitted {
                label.push_str(", untracked files not counted");
            }
            facts.push(crate::ui_controls::uncommitted_glyph(
                label,
                design::COMPACT_ICON_SIZE,
            ));
        }
        if let (Some(ahead), Some(behind)) = (worktree.ahead, worktree.behind)
            && (ahead > 0 || behind > 0)
        {
            let counts = match (ahead, behind) {
                (ahead, 0) => format!("↑{ahead}"),
                (0, behind) => format!("↓{behind}"),
                (ahead, behind) => format!("↑{ahead} ↓{behind}"),
            };
            facts.push(crate::interaction::tooltip(
                design::caption(counts)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None),
                format!("{ahead} ahead of and {behind} behind its upstream"),
            ));
        }
        if let Some(pr) = indicators.pull_request {
            if pr.review_requested() {
                facts.push(badge(
                    if pr.review_requested_again {
                        "Review again"
                    } else {
                        "Review"
                    },
                    Tone::Themed(design::accent_color),
                ));
            }
            if let Some(checks) = pr.active_checks() {
                facts.push(crate::sidebar::check_indicator(checks));
            }
        }
        facts
    }

    /// The candidate filed from the checkout; pressing it opens its page.
    fn candidate(&self, candidate: &'a Candidate) -> Element<'a, Action> {
        let (icon, color, state) = crate::candidates_ui::state_look(&candidate.state);
        let button = widget::button::custom(
            widget::row::with_children(vec![
                widget::icon(icon.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                        widget::svg::Style {
                            color: Some(color(theme)),
                        }
                    })))
                    .into(),
                crate::ui_controls::FadeText::caption("Candidate").into(),
            ])
            .spacing(space::XXS)
            .align_y(Alignment::Center),
        )
        .name(format!("Open candidate {}", candidate.title))
        .class(crate::ui_controls::control_style(false, None))
        .padding([space::XXS, space::XS])
        .on_press_maybe(self.gated(Action::OpenCandidate(candidate.id)));
        crate::interaction::tooltip(button, format!("{state} candidate: {}", candidate.title))
    }

    /// The sessions working in a checkout, the first few of them unless
    /// the user asked for all, then the control that shows the rest or
    /// folds them again. `place` names the checkout for that control.
    fn sessions(&self, row: (ProjectId, WorktreeId), place: &str) -> Option<Element<'a, Action>> {
        let sessions = self.state.sessions.get(&row).filter(|s| !s.is_empty())?;
        let expanded = self.state.expanded.contains(&row);
        let shown = if expanded {
            sessions.len()
        } else {
            shown_sessions(sessions)
        };
        let mut chips: Vec<Element<'a, Action>> = sessions[..shown]
            .iter()
            .map(|session| self.session(session))
            .collect();
        let hidden = &sessions[shown..];
        if expanded && shown > shown_sessions(sessions) {
            chips.push(self.disclosure(
                row,
                "Show fewer".to_owned(),
                format!("Show fewer sessions in {place}"),
                false,
            ));
        } else if !hidden.is_empty() {
            let mut name = format!("Show all {} sessions in {place}", sessions.len());
            let waiting = hidden
                .iter()
                .filter(|s| matches!(s.state, AgentState::Waiting(_)))
                .count();
            let running = hidden
                .iter()
                .filter(|s| matches!(s.state, AgentState::Working | AgentState::Starting))
                .count();
            if waiting > 0 {
                name.push_str(&format!(", {waiting} more waiting for you"));
            }
            if running > 0 {
                name.push_str(&format!(", {running} more working"));
            }
            chips.push(self.disclosure(row, format!("{} more", hidden.len()), name, true));
        }
        Some(
            // Set apart more across than down, so a session's pane count
            // reads as its own and not as the start of the next.
            widget::row::with_children(chips)
                .spacing(space::M)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(space::XXS)
                .into(),
        )
    }

    /// The control that lists a checkout's other sessions, or folds them.
    fn disclosure(
        &self,
        row: (ProjectId, WorktreeId),
        label: String,
        name: String,
        all: bool,
    ) -> Element<'a, Action> {
        let button = widget::button::custom(
            design::caption(label)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None),
        )
        .name(name.clone())
        .id(disclosure_id(row))
        .class(crate::ui_controls::control_style(false, None))
        .padding([space::XXS, space::XS])
        .on_press_maybe(self.gated(Action::ShowAllSessions { row, all }));
        crate::interaction::tooltip(button, name)
    }

    /// A session working in the checkout: its mark and title, and how many
    /// panes it has there; pressing it goes to the one that most needs the
    /// user.
    fn session(&self, session: &'a Session) -> Element<'a, Action> {
        let glyph: Element<'a, Action> = match (session.state, session.provider) {
            (AgentState::Working, _) => crate::sidebar::attention_mark(AttentionState::Working, 12),
            (AgentState::Waiting(state), _) => {
                crate::sidebar::attention_mark(state, design::COMPACT_ICON_SIZE)
            }
            (_, Some(provider)) => widget::icon(crate::ui_controls::provider_icon(provider))
                .size(design::COMPACT_ICON_SIZE)
                .into(),
            (_, None) => widget::icon(Icon::Terminal.handle())
                .size(design::COMPACT_ICON_SIZE)
                .into(),
        };
        let mut description = format!("{}, {}", session.title, session.state.label());
        if session.panes > 1 {
            description.push_str(&format!(", {} panes here", session.panes));
        }
        let mut content = vec![
            glyph,
            // Every session is as wide as the others, so a long title fades
            // at the same length as its neighbours'.
            crate::ui_controls::FadeText::caption(session.title.as_str())
                .width(Length::Fill)
                .into(),
        ];
        if session.panes > 1 {
            content.push(
                design::caption(format!("×{}", session.panes))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        let button = widget::button::custom(
            widget::row::with_children(content)
                .spacing(space::XXS)
                .align_y(Alignment::Center),
        )
        .name(format!("Go to {description}"))
        .class(crate::ui_controls::control_style(false, None))
        .padding([space::XXS, space::XS])
        .width(Length::Fill)
        .on_press_maybe(self.gated(Action::FocusPane(session.lead)));
        // As wide as the others, or as the pane when it is narrower.
        widget::container(crate::interaction::tooltip(button, description))
            .width(Length::Fill)
            .max_width(SESSION_WIDTH)
            .into()
    }

    fn worktree_menu(
        &self,
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
        primary: bool,
    ) -> Element<'a, Action> {
        let menu = Menu::Worktree(project.id, worktree.id);
        let open = self.state.menu == Some(menu);
        let deleting = worktree.deletion == Some(RowDeletion::Deleting);
        let anchor = icon_button(Icon::More, format!("{} actions", worktree.label()))
            .compact()
            .id(menu.control_id("actions"))
            .selected(open)
            .on_press_maybe(
                self.gated(Action::Menu((!open).then_some(menu)))
                    .filter(|_| !deleting),
            );
        let content = (open && !self.modal_open && !deleting).then(|| {
            let git = project.kind == ProjectKind::Git;
            let branch = worktree.branch.as_deref().filter(|_| !worktree.detached);
            let command = |command| {
                Action::Sidebar(SidebarAction::ProjectCommand {
                    project_id: project.id,
                    worktree_id: Some(worktree.id),
                    command,
                })
            };
            let mut items: Vec<Element<'a, Action>> = vec![
                popover_item(
                    Icon::Open.handle(),
                    "Open",
                    "Show its panes",
                    Action::Sidebar(SidebarAction::ActivateRow(Activation::open(
                        Current::Worktree(project, worktree),
                    ))),
                )
                .into(),
                popover_item(
                    Icon::Chat.handle(),
                    "New thread here",
                    "A chat working in this checkout",
                    command(ProjectCommand::NewChannel),
                )
                .into(),
                popover_item(
                    Icon::Terminal.handle(),
                    "New terminal here",
                    "A shell in this checkout",
                    command(ProjectCommand::NewTerminal),
                )
                .into(),
                design::horizontal_rule(),
            ];
            if git {
                let detached = "Detached HEAD has no branch";
                items.push(
                    popover_item(
                        Icon::Branch.handle(),
                        "Copy branch",
                        branch.unwrap_or(detached),
                        command(ProjectCommand::CopyBranch),
                    )
                    .on_press_maybe(branch.map(|_| command(ProjectCommand::CopyBranch)))
                    .into(),
                );
            }
            items.push(
                popover_item(
                    Icon::CopyPath.handle(),
                    "Copy path",
                    crate::ui_controls::display_path(&worktree.path),
                    command(ProjectCommand::CopyPath),
                )
                .into(),
            );
            if git {
                items.push(
                    popover_item(
                        Icon::WorktreeAdd.handle(),
                        "New worktree from this branch…",
                        branch.map_or("Detached HEAD has no branch".into(), |branch| {
                            format!("Starting at {branch}")
                        }),
                        command(ProjectCommand::NewWorktreeFromBranch),
                    )
                    .on_press_maybe(branch.map(|_| command(ProjectCommand::NewWorktreeFromBranch)))
                    .into(),
                );
                if project.github_ready {
                    let pr = worktree.pull_request();
                    items.push(
                        popover_item(
                            Icon::PullRequest.handle(),
                            if pr.is_some() {
                                "Open pull request"
                            } else {
                                "Create pull request…"
                            },
                            pr.map_or_else(
                                || "On GitHub".to_owned(),
                                |pr| format!("#{}", pr.number),
                            ),
                            command(ProjectCommand::PullRequest),
                        )
                        .on_press_maybe(branch.map(|_| command(ProjectCommand::PullRequest)))
                        .into(),
                    );
                }
            }
            items.push(self.reveal_item(command(ProjectCommand::Reveal)));
            items.extend(self.editor_items(command));
            if git {
                items.push(design::horizontal_rule());
                let refusal = if primary {
                    Some("The main checkout is the repository itself")
                } else if worktree.locked {
                    Some("Unlock it with git worktree unlock first")
                } else {
                    None
                };
                let merged = worktree
                    .pull_request()
                    .is_some_and(|pr| pr.state == Some(WorktreePullRequestState::Merged));
                items.push(
                    popover_item(
                        Icon::Delete.handle(),
                        "Delete worktree…",
                        refusal.unwrap_or(if merged {
                            "Its pull request is merged"
                        } else {
                            "Asks first, and checks for unsaved work"
                        }),
                        command(ProjectCommand::Delete),
                    )
                    .on_press_maybe(refusal.is_none().then(|| command(ProjectCommand::Delete)))
                    .into(),
                );
            }
            pointer_moves_focus(widget::column::with_children(items).width(MENU_WIDTH))
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            self.menu_close(menu),
        )
    }
}

/// A durable fact about a checkout, as a small muted glyph with its name.
fn mark<'a>(icon: Icon, name: &'static str) -> Element<'a, Action> {
    crate::interaction::tooltip(
        widget::icon(icon.handle())
            .size(design::COMPACT_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::muted_icon_color(theme)),
                }
            }))),
        name,
    )
}

fn editor_icon(editor: &SidebarEditor) -> widget::icon::Handle {
    if std::path::Path::new(&editor.icon).is_absolute() {
        widget::icon::from_path(std::path::PathBuf::from(&editor.icon))
    } else {
        widget::icon::from_name(editor.icon.as_str()).handle()
    }
}

/// How many checkouts the project lists, the main one included, as
/// `git worktree list` counts them.
fn worktree_count(project: &SidebarProject) -> String {
    match project.worktrees.len() {
        1 => "1 worktree".to_owned(),
        count => format!("{count} worktrees"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::RepositoryId;

    /// Each kind of wait the sidebar names is named in a checkout's row too,
    /// rather than reading as an unnamed wait.
    #[test]
    fn each_named_wait_has_its_own_words() {
        let unnamed = AgentState::Waiting(AttentionState::Waiting).label();
        let mut said = std::collections::HashSet::new();
        for state in AttentionState::ALL
            .into_iter()
            .filter(|state| state.waits_on_user() && *state != AttentionState::Waiting)
        {
            let label = AgentState::Waiting(state).label();
            assert_ne!(label, unnamed, "{state:?}");
            assert!(said.insert(label), "{state:?}: {label}");
        }
    }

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
            row_name(tree, false, false, &indicators, 0)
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
        assert!(name.contains("pull request #20, Open as of "), "{name}");
        assert!(!name.contains("review requested"), "{name}");
        let pr = project.worktrees[0].pull_request().unwrap();
        assert_eq!(pr.shown_state(), None);
        assert_eq!(pr.active_checks(), None);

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
                Entry::Empty { .. } => "empty".to_owned(),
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
    /// names the folder a person opened, and a bare repository, which has no
    /// checkout, keeps its own path. The project menu's Copy path item names
    /// the same [`SidebarProject::folder`]; this renders only the heading.
    #[test]
    fn a_project_is_shown_by_its_folder_not_its_git_directory() {
        use cosmic::iced::advanced::{layout, mouse, widget::Tree};

        let shortcuts = crate::settings::KeyboardShortcuts::default();
        // Git lists a bare repository itself as its first worktree.
        for (key, first, folder) in [
            ("/src/acme-api/.git", "/src/acme-api", "/src/acme-api"),
            ("/src/mirror.git", "/src/mirror.git", "/src/mirror.git"),
        ] {
            let mut entity = project(
                "acme-api",
                vec![
                    worktree(first, "main", 0),
                    worktree("/src/acme-api-fix", "fix", 0),
                ],
            );
            entity.repository = key.into();
            assert_eq!(entity.folder(), std::path::Path::new(folder));
            let projects = [entity];
            let state = State::default();
            let view = View {
                state: &state,
                projects: &projects,
                editors: &[],
                device: None,
                current: None,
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
        let buttons =
            widths.map(|width| header_controls(&state, &projects, width)[FILTER_TOGGLE_ID]);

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
        projects[0]
            .worktrees
            .iter_mut()
            .find(|row| row.path == std::path::Path::new("/src/tools-a"))
            .unwrap()
            .set_pull_request(crate::sidebar::SidebarPullRequest {
                number: 7,
                title: "Fix a".into(),
                url: "https://github.com/acme/tools/pull/7".parse().unwrap(),
                head_ref: "fix-a".into(),
                head_repository: None,
                author: None,
                draft: false,
                checks: crate::sidebar::CheckStatus::Unknown,
                state: None,
                needs_review: false,
                review_requested_again: false,
                head_oid: None,
                reader: None,
                base_ref: "main".into(),
                updated_at_unix_ms: None,
                review: None,
                merges_cleanly: None,
                size: None,
                holds: Default::default(),
            });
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
        let mut used = pane("used", AgentState::Idle, 0);
        used.last_used = Some(3);
        let mut just_used = pane("just used", AgentState::Idle, 1);
        just_used.last_used = Some(0);
        let agents = vec![
            in_channel(pane("old", AgentState::Idle, 2), channel(1)),
            used,
            pane("shell", AgentState::Shell, 9),
            pane("working", AgentState::Working, 3),
            just_used,
            pane("tab", AgentState::Idle, 7),
            in_channel(pane("new", AgentState::Idle, 8), channel(5)),
            pane("asks", AgentState::Waiting(AttentionState::Approval), 4),
            pane("starting", AgentState::Starting, 5),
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

    /// A channel's panes whose tabs read the same are one session, so a chat
    /// that goes on with a channel under its name is not listed twice; the
    /// session goes to the one that most needs the user. A pane titled apart
    /// from the rest of its channel is listed under its own title, as its tab
    /// reads.
    #[test]
    fn a_channels_panes_that_read_the_same_are_one_session() {
        let login = channel(0);
        let first = in_channel(pane("Fix the login race", AgentState::Idle, 0), login);
        let second = in_channel(pane("Fix the login race", AgentState::Working, 1), login);
        let apart = in_channel(pane("Review the retry budget", AgentState::Idle, 2), login);
        let elsewhere = in_channel(pane("Fix the login race", AgentState::Idle, 3), channel(0));
        let alone = pane("Fix the login race", AgentState::Idle, 4);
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
        assert_eq!(listed[0].state, AgentState::Working);
        assert_eq!((listed[1].lead, listed[1].panes), (apart.card, 1));
        assert_eq!((listed[3].lead, listed[3].panes), (alone.card, 1));
    }

    /// A pane renamed in a projection that moved only titles is listed under
    /// its new name, apart from the panes that still read as it did.
    #[test]
    fn a_renamed_pane_is_listed_under_its_new_name() {
        let listed = channel(0);
        let first = in_channel(pane("Conversation", AgentState::Idle, 0), listed);
        let second = in_channel(pane("Conversation", AgentState::Idle, 1), listed);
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
                .map(|n| pane("a", AgentState::Working, n))
                .chain((0..idle).map(|n| pane("i", AgentState::Idle, n)))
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
                .map(|n| pane(&format!("session {n}"), AgentState::Idle, n))
                .collect(),
        )]));
        let shown = |state: &State| {
            let view = View {
                state,
                projects: &projects,
                editors: &[],
                device: None,
                current: None,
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
            folded.iter().any(|n| n == "Go to session 0, idle"),
            "{folded:?}"
        );

        // The control that replaces the pressed one keeps the keyboard.
        assert!(matches!(
            state.update(Action::ShowAllSessions { row, all: true }),
            Some(Effect::Focus(id)) if id == disclosure_id(row)
        ));
        let all = shown(&state);
        assert_eq!(sessions(&all), 40);
        assert!(all.iter().any(|name| name == "Show fewer sessions in main"));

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
                state: AgentState::Idle,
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
            modal_open: false,
            shortcuts: &crate::settings::KeyboardShortcuts::default(),
        };
        names(view.project_heading(project, true))
    }

    /// The accessible names an element publishes, in tree order.
    fn names(mut element: Element<'_, Action>) -> Vec<String> {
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
            .filter_map(|node| node.node().label().map(ToOwned::to_owned))
            .collect()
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
        assert_eq!(worktree_labels(&state, &projects), ["# notes", "empty"]);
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
}
