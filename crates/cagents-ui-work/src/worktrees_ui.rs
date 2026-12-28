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
    borrow::Cow,
    collections::{HashMap, hash_map},
    hash::{Hash, Hasher},
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use crate::{
    agent::{Provider, standing::Standing},
    candidates::{Candidate, CandidateId, steward::Mode},
    design::{self, Tone, space},
    model::{CardId, ChannelId, ProjectId, ProjectKind, WorktreeId},
    settings::PullRequestFilter,
    sidebar::{
        AttentionState, GitHubOffer, ProjectCommand, RowDeletion, SidebarAction, SidebarEditor,
        SidebarProject, SidebarWorktree, WorktreeOperationPhase, WorktreeOperationRow,
        WorktreePullRequestState,
        navigation::{Activation, Current},
    },
    ui_controls::{
        Close, Icon, badge, icon_button, placeholder, pointer_moves_focus, popover, popover_choice,
        popover_item,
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

/// How far the setup commands of a new worktree got, in the terminal they
/// run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    Running,
    Finished,
    Failed,
    /// Its terminal didn't start, so nothing ran.
    NotStarted,
    /// Its terminal was lost while the commands ran, or before.
    Interrupted,
}

impl Setup {
    fn words(self) -> &'static str {
        match self {
            Self::Running => "Setting up",
            Self::Finished => "Setup finished",
            Self::Failed => "Setup failed",
            Self::NotStarted => "Setup didn't start",
            Self::Interrupted => "Setup was interrupted",
        }
    }

    fn mark<'a>(self) -> Element<'a, Action> {
        let (icon, color): (_, fn(&cosmic::Theme) -> iced::Color) = match self {
            Self::Running => return crate::sidebar::attention_mark(AttentionState::Working, 12),
            Self::Finished => (Icon::Check, design::success_color),
            Self::Failed | Self::NotStarted | Self::Interrupted => {
                (Icon::Warning, design::destructive_color)
            }
        };
        crate::work_ui::sized_glyph(icon, color, design::COMPACT_ICON_SIZE)
    }
}

/// What an agent or terminal working in a checkout is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Agent(Standing),
    /// A shell running no agent.
    Shell,
    /// The terminal that runs the checkout's setup commands.
    Setup(Setup),
}

impl AgentState {
    fn label(self) -> Cow<'static, str> {
        match self {
            Self::Agent(standing) => standing.in_sentence().into(),
            Self::Shell => "terminal".into(),
            Self::Setup(setup) => setup.words().into(),
        }
    }

    pub const fn waits_on_user(self) -> bool {
        matches!(self, Self::Agent(standing) if standing.waits_on_user())
    }

    /// Where a session sorts: what needs the user, then what is running.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Agent(
                Standing::Approval
                | Standing::Plan
                | Standing::Question
                | Standing::Waiting
                | Standing::Failed(_),
            )
            | Self::Setup(Setup::Failed | Setup::NotStarted | Setup::Interrupted) => 0,
            Self::Agent(Standing::Limited) => 1,
            Self::Agent(Standing::Working | Standing::Stopping) | Self::Setup(Setup::Running) => 2,
            Self::Agent(Standing::Starting) => 3,
            Self::Agent(Standing::Background) => 4,
            Self::Agent(Standing::NotConnected) => 5,
            // One that says nothing of itself and one that ended are found
            // by when the user was last in them, as an idle one is.
            Self::Agent(Standing::Idle | Standing::Running | Standing::NotRunning) => 6,
            Self::Shell | Self::Setup(Setup::Finished) => 7,
        }
    }

    /// Whether a folded checkout still lists it: those ranked before one
    /// with only something left in the background.
    fn active(self) -> bool {
        self.rank() < Self::Agent(Standing::Background).rank()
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
/// it goes to. A setup terminal is always apart, for its state to show.
fn sessions(agents: &[Agent]) -> Vec<Session> {
    let mut sorted: Vec<&Agent> = agents.iter().collect();
    sorted.sort_by_cached_key(|agent| agent_order(agent));
    let mut sessions: Vec<Session> = Vec::new();
    let mut alike: HashMap<(ChannelId, Option<Provider>, &str), usize> = HashMap::new();
    for agent in sorted {
        if let Some(channel) = agent.channel
            && !matches!(agent.state, AgentState::Setup(_))
        {
            match alike.entry((channel.id, agent.provider, agent.title.as_str())) {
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

/// Which menu is open: a row's actions, or the pull request filter's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Menu {
    Project(ProjectId),
    /// A folder project's root row: its project's actions, opened from the
    /// row rather than from the heading above it.
    Folder(ProjectId),
    Worktree(ProjectId, WorktreeId),
    /// The pull request filter's choices, in the header.
    PullRequests,
}

impl Menu {
    /// The row itself, which opens what it lists.
    pub fn row_id(self) -> widget::Id {
        self.control_id("open")
    }

    /// The control that opens this menu.
    pub fn actions_id(self) -> widget::Id {
        self.control_id("actions")
    }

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
    /// Opens a menu from its control, or closes the open one.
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
    /// Lists only the checkouts with, or without, a pull request.
    PullRequests(PullRequestFilter),
    /// Opens the page of the candidate filed from a checkout.
    OpenCandidate(CandidateId),
    /// Lists every session working in a checkout, or only the first few.
    ShowAllSessions {
        row: (ProjectId, WorktreeId),
        all: bool,
    },
    /// A row has shown why its worktree wasn't created.
    CreationReasonShown(crate::model::OperationId),
    /// A row has shown why its worktree is still there.
    DeletionReasonShown(WorktreeId),
}

impl Action {
    /// Whether this only closes the open menu, which nothing ever needs to
    /// refuse.
    pub fn closes_menu(&self) -> bool {
        matches!(self, Self::Menu(None) | Self::Dismiss(_))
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
    /// Put the keyboard in the menu just opened, whose container this is,
    /// if a key opened it: see [`crate::ui_controls::enter_popover`].
    EnterMenu(widget::Id),
    Layout(Layout),
    Sidebar(SidebarAction),
    FocusPane(CardId),
    /// Remember the pull request filter.
    SavePullRequestFilter(PullRequestFilter),
    OpenCandidate(CandidateId),
    /// The person can read on its row why this creation made no worktree.
    CreationReasonShown(crate::model::OperationId),
    /// The person can read on its row why this worktree wasn't deleted.
    DeletionReasonShown(WorktreeId),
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
    /// What stands for a Git project with no checkout to list yet, or why a
    /// project could not be read, over any checkouts it last listed.
    Note {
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
            Self::Note { id, .. } => (3u8, id).hash(&mut hasher),
            Self::Folder { id, .. } => (4u8, id).hash(&mut hasher),
        }
        hasher.finish()
    }

    /// The menu of this line's actions, if it has one.
    fn menu(&self) -> Option<Menu> {
        match *self {
            Self::Project { id, .. } => Some(Menu::Project(id)),
            Self::Folder { id, .. } => Some(Menu::Folder(id)),
            Self::Worktree {
                id, worktree_id, ..
            } => Some(Menu::Worktree(id, worktree_id)),
            Self::Operation { .. } | Self::Note { .. } => None,
        }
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
    /// Whether the daemon keeps a steward queue to put a checkout's work on.
    steward_queue: bool,
    entries: Vec<Entry>,
    /// The projects revision, query and pull request filter the entries
    /// were listed from.
    listed: Option<(u64, String, PullRequestFilter)>,
    pull_requests: PullRequestFilter,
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
    /// a right click or key opened it on, or the row's actions control.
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

    /// Whether the window offers candidates, which the view switches to.
    pub fn offer_candidates(&mut self, offered: bool) {
        self.hides_candidates = !offered;
    }

    /// Whether the daemon keeps a steward queue, which a worktree's menu then
    /// offers to put its work on.
    pub fn offer_steward_queue(&mut self, offered: bool) {
        self.steward_queue = offered;
    }

    /// Forgets the view when the pane closes, its filter with it, as the
    /// board forgets its own.
    pub fn reset(&mut self) {
        self.filter = SearchToggle::default();
        self.menu = None;
        self.entries.clear();
        self.listed = None;
        self.agents.clear();
        self.sessions.clear();
        self.expanded.clear();
        self.homes.clear();
    }

    /// Lists the rows again if the projects or the query changed since.
    ///
    /// A menu closes with the row it opened from, and with it goes the
    /// keyboard inside: this returns the control nearest that row, for the
    /// keyboard to go to.
    pub fn refresh(&mut self, revision: u64, projects: &[SidebarProject]) -> Option<widget::Id> {
        if self.listed.as_ref().is_some_and(|(listed, query, filter)| {
            *listed == revision && *query == self.filter.query() && *filter == self.pull_requests
        }) {
            return None;
        }
        let before = std::mem::replace(
            &mut self.entries,
            list(projects, self.filter.query(), self.pull_requests),
        );
        self.listed = Some((revision, self.filter.query().to_owned(), self.pull_requests));
        let gone = self.menu.filter(|menu| !self.lists(*menu))?;
        self.menu = None;
        self.beside(&before, gone)
    }

    /// The control nearest the row of `gone`, which is no longer listed as it
    /// was in `before`: that of the next row of its project, else of the one
    /// above, else of whatever is left below.
    fn beside(&self, before: &[Entry], gone: Menu) -> Option<widget::Id> {
        let at = before.iter().position(|entry| entry.menu() == Some(gone))?;
        let (above, below) = (&before[..at], &before[at + 1..]);
        below
            .iter()
            .take_while(|entry| !matches!(entry, Entry::Project { .. }))
            .chain(above.iter().rev())
            .chain(below)
            .filter_map(Entry::menu)
            .find(|menu| self.lists(*menu))
            .map(|menu| match menu {
                // A project's heading isn't pressed itself.
                Menu::Project(_) => menu.control_id("actions"),
                _ => menu.row_id(),
            })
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

    /// Whether what `menu` opens from is still shown.
    fn lists(&self, menu: Menu) -> bool {
        // The filter stands in the header, whatever is listed.
        if menu == Menu::PullRequests {
            return true;
        }
        self.entries.iter().any(|entry| entry.menu() == Some(menu))
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Filter(event) => {
                // Opening or typing in the filter takes over from any open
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
                Some(Effect::EnterMenu(crate::ui_controls::popover_scope(
                    &self.menu_opener(menu),
                )))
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
            Action::CreationReasonShown(creation) => Some(Effect::CreationReasonShown(creation)),
            Action::DeletionReasonShown(worktree) => Some(Effect::DeletionReasonShown(worktree)),
            Action::PullRequests(filter) => {
                self.menu = None;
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
        focused: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let view = View {
            state: self,
            projects,
            editors,
            device,
            current,
            modal_open,
            focused,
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
                    Entry::Note { project, id }
                },
            );
            continue;
        }
        if entity.read_failure().is_some() {
            entries.push(Entry::Note { project, id });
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
    unreadable: bool,
) -> String {
    let mut name = match &worktree.deletion {
        // Pressing a row being deleted goes nowhere.
        Some(RowDeletion::Deleting) => format!("{}, deleting", worktree.label()),
        Some(RowDeletion::Failed { reason, review, .. }) => format!(
            "Open {}, {}: {reason}",
            worktree.label(),
            if *review {
                "not deleted"
            } else {
                "delete failed"
            }
        ),
        None => format!("Open {}", worktree.label()),
    };
    if primary {
        name.push_str(", main checkout");
    }
    if current {
        name.push_str(", current");
    }
    if unreadable {
        name.push_str(", unavailable");
    }
    if let Some(dirty) = worktree.dirty.as_ref().filter(|_| !unreadable)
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
            name.push_str(&pr.state_words_in_sentence());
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
    /// Whether this is the focused pane, which is then on screen.
    focused: bool,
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
        // In a pane beside a chat, the controls that do not fit wrap
        // beneath the title rather than run past the pane's edge.
        let toolbar = crate::ui_controls::pane_toolbar(design::title("Worktrees"))
            .push_flexible(filter, crate::ui_controls::search_toggle::MIN_WIDTH)
            .push(self.pull_request_picker())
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

    /// Which worktrees are listed, by whether they have a pull request, as a
    /// menu button showing the choice.
    fn pull_request_picker(&self) -> Element<'a, Action> {
        let current = self.state.pull_requests;
        let menu = Menu::PullRequests;
        let open = self.state.menu == Some(menu);
        let label = match current {
            PullRequestFilter::Any => "Any PR",
            PullRequestFilter::With => "With PR",
            PullRequestFilter::Without => "Without PR",
        };
        let anchor = widget::button::custom(
            widget::row::with_children(vec![
                widget::icon(Icon::PullRequest.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                design::body(label)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                widget::icon(Icon::ChevronDown.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name("Filter by pull request")
        .id(widget::Id::new(PULL_REQUESTS_CONTROL_ID))
        .class(crate::ui_controls::control_style(
            open || current != PullRequestFilter::Any,
            None,
        ))
        .padding([space::XS, space::S])
        .on_press_maybe(self.gated(Action::Menu((!open).then_some(menu))));
        let content = (open && !self.modal_open).then(|| {
            pointer_moves_focus(
                widget::column::with_children(
                    PullRequestFilter::ALL
                        .into_iter()
                        .map(|filter| {
                            popover_choice(
                                match filter {
                                    PullRequestFilter::Any => Icon::Grid,
                                    PullRequestFilter::With => Icon::PullRequest,
                                    PullRequestFilter::Without => Icon::DraftPullRequest,
                                }
                                .handle(),
                                filter.label(),
                                "",
                                current == filter,
                                Action::PullRequests(filter),
                            )
                            .into()
                        })
                        .collect::<Vec<_>>(),
                )
                .width(MENU_WIDTH),
            )
        });
        popover(
            crate::interaction::tooltip(anchor, current.label()),
            content,
            widget::popover::Position::Bottom,
            Close::new(
                Action::Menu(None),
                widget::Id::new(PULL_REQUESTS_CONTROL_ID),
                Action::Dismiss,
            ),
        )
    }

    fn body(&self) -> Element<'a, Action> {
        if self.projects.is_empty() {
            return placeholder("No projects are open")
                .icon(Icon::Worktree.handle())
                .detail("Open a Git project and its worktrees appear here.")
                .action(crate::ui_controls::open_folder(
                    self.sidebar(SidebarAction::OpenRepositoryPicker),
                ))
                .into();
        }
        let entries = &self.state.entries;
        if entries.is_empty() {
            // The pull request filter may be what hides the one looked for.
            let searched = match self.state.pull_requests {
                PullRequestFilter::Any => "No project, branch or pull request",
                PullRequestFilter::With => "No project or worktree with a pull request",
                PullRequestFilter::Without => "No project or worktree without a pull request",
            };
            return placeholder("No worktrees match")
                .icon(Icon::Search.handle())
                .detail(format!(
                    "{searched} mentions “{}”.",
                    self.state.filter.query().trim()
                ))
                .into();
        }
        let keys = entries.iter().map(Entry::key).collect();
        let open = self.state.menu.and_then(|menu| {
            entries
                .iter()
                .find(|entry| match (entry, menu) {
                    (Entry::Project { id, .. }, Menu::Project(project))
                    | (Entry::Folder { id, .. }, Menu::Folder(project)) => *id == project,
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
                .id(widget::Id::new("worktrees.list"))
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
            Entry::Note { project, id } => self.project(project, id).map_or_else(skipped, |p| {
                // On the name column, under the project's name.
                widget::container(
                    design::caption(match (p.read_failure(), p.stand_in()) {
                        (Some(reason), _) => {
                            format!("This project could not be read: {reason}")
                        }
                        (None, Some(crate::sidebar::StandIn::Waiting(device))) => {
                            format!("This project loads once {device} is back.")
                        }
                        (None, _) if p.reloading => "Reading worktrees…".to_owned(),
                        (None, _) => "No worktrees listed yet.".to_owned(),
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
        let icon = crate::ui_controls::icon_slot::<Action>(crate::ui_controls::project_icon(
            project.avatar.as_ref(),
            design::ROW_ICON_SIZE,
        ));
        let (mut working, mut waiting) = (0, 0);
        let rows = project
            .worktrees
            .iter()
            .map(|worktree| (project.id, worktree.id))
            .chain(
                project
                    .folder_key()
                    .map(|key| (key.project_id, key.worktree_id)),
            );
        for row in rows {
            for agent in self.state.agents.get(&row).into_iter().flatten() {
                match agent.state {
                    AgentState::Agent(Standing::Working | Standing::Stopping) => working += 1,
                    state if state.waits_on_user() => waiting += 1,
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
        let place = if project.kind == ProjectKind::Git {
            "this project's worktrees"
        } else {
            "this project"
        };
        if working > 0 {
            title.push(crate::interaction::tooltip(
                widget::row::with_children(vec![
                    crate::ui_controls::activity_spinner(12.0, design::activity_color),
                    design::caption(working.to_string()).into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center),
                format!("{working} working in {place}"),
            ));
        }
        if waiting > 0 {
            let tip = if waiting == 1 {
                format!("1 agent waiting for you in {place}")
            } else {
                format!("{waiting} agents waiting for you in {place}")
            };
            title.push(crate::interaction::tooltip(
                badge(
                    format!("{waiting} waiting"),
                    Tone::Themed(design::warning_color),
                ),
                tip,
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
        // A new worktree needs the repository that could not be read.
        if project.kind == ProjectKind::Git && project.read_failure().is_none() {
            title.push(
                icon_button(Icon::WorktreeAdd, "New worktree…")
                    .on_press_maybe(self.sidebar(SidebarAction::NewWorktree {
                        project_id: project.id,
                        repository: project.repository.clone(),
                    }))
                    .into(),
            );
        }
        title.push(self.project_menu(
            project,
            Menu::Project(project.id),
            format!("{} actions", project.name),
        ));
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

    /// A project's actions, opened by a control named `label`. `menu` is
    /// where they open from: the project's heading, or a folder project's
    /// own row.
    fn project_menu(
        &self,
        project: &'a SidebarProject,
        menu: Menu,
        label: String,
    ) -> Element<'a, Action> {
        let open = self.state.menu == Some(menu);
        let anchor = icon_button(Icon::More, label)
            .compact()
            .id(menu.actions_id())
            .selected(open)
            .on_press_maybe(self.gated(Action::Menu((!open).then_some(menu))));
        let content = (open && !self.modal_open).then(|| {
            pointer_moves_focus(
                widget::column::with_children(self.project_items(project)).width(MENU_WIDTH),
            )
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            self.menu_close(menu),
        )
    }

    /// What a project's menu offers. One that could not be read keeps its
    /// path and the way to take it off the list, since the rest works on the
    /// folder.
    fn project_items(&self, project: &'a SidebarProject) -> Vec<Element<'a, Action>> {
        let unreadable = project.read_failure().is_some();
        let command = |command| {
            Action::Sidebar(SidebarAction::ProjectCommand {
                project_id: project.id,
                worktree_id: None,
                command,
            })
        };
        let mut items: Vec<Element<'a, Action>> = Vec::new();
        if !unreadable {
            items.push(self.reveal_item(command(ProjectCommand::Reveal)));
        }
        items.push(
            popover_item(
                Icon::CopyPath.handle(),
                "Copy path",
                crate::ui_controls::display_path(project.folder()),
                command(ProjectCommand::CopyPath),
            )
            .into(),
        );
        if !unreadable {
            items.extend(self.editor_items(command));
        }
        if !unreadable && project.kind == ProjectKind::Git && project.github_ready {
            items.push(
                popover_item(
                    Icon::Browser.handle(),
                    "Open repository on GitHub",
                    "",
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
                    Some(device) => format!("Its files stay on {device}"),
                    None => "Its files stay on disk".to_owned(),
                },
                command(ProjectCommand::Remove),
            )
            .into(),
        );
        items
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
                "",
                action,
            ),
            None => popover_item(
                Icon::OpenFolder.handle(),
                "Show in file manager",
                "",
                action,
            ),
        }
        .into()
    }

    /// The editors that open these checkouts; see
    /// [`SidebarModel::external_editors`](crate::sidebar::SidebarModel::external_editors).
    fn editor_items(
        &self,
        command: impl Fn(ProjectCommand) -> Action,
    ) -> impl Iterator<Item = Element<'a, Action>> {
        self.editors.iter().map(move |editor| {
            popover_item(
                crate::external_editor::icon(editor),
                editor.open_label(),
                "",
                command(ProjectCommand::OpenEditor(editor.id.clone())),
            )
            .into()
        })
    }

    /// Why something failed, as its row says it. Read in the focused pane it
    /// reports `shown`, and the status bar stops saying it too. `key` tells
    /// one reason from another.
    fn reason(
        &self,
        said: impl Into<Element<'a, Action>>,
        key: impl Clone + PartialEq + 'static,
        shown: Action,
    ) -> Element<'a, Action> {
        let said: Element<'a, Action> = said.into();
        // A dialog over the pane refuses the report. The sensor is made
        // afresh each time the reason can be read again.
        if self.focused && !self.modal_open {
            iced::widget::sensor(said)
                .key(key)
                .delay(std::time::Duration::from_secs(1))
                .on_show(move |_| shown.clone())
                .into()
        } else {
            said
        }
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
        let id = operation.id;
        let detail = design::caption(operation.detail.as_str())
            .class(cosmic::theme::Text::Custom(if failed {
                design::warning_text
            } else {
                design::muted_text
            }))
            .width(Length::Fill);
        let detail = if failed {
            self.reason(
                detail,
                (id, operation.detail.clone()),
                Action::CreationReasonShown(id),
            )
        } else {
            detail.into()
        };
        let mut row = vec![
            glyph,
            widget::column::with_children(vec![
                design::body(operation.label.as_str())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                detail,
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
        ];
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
        let menu = Menu::Folder(project.id);
        title.push(self.project_menu(
            project,
            menu,
            format!("{} project folder actions", project.name),
        ));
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
        let selected = current || self.state.menu == Some(menu);
        let button = widget::button::custom(lines)
            .name(name)
            .id(menu.row_id())
            .class(crate::work_ui::card_style(selected))
            .padding([space::XS + space::XXS, ROW_INSET])
            .width(Length::Fill)
            .on_press_maybe(self.sidebar(SidebarAction::ActivateRow(Activation::open(
                Current::Project(project),
            ))));
        crate::interaction::row_menu(button, (!self.modal_open).then_some(Action::RowMenu(menu)))
    }

    /// A checkout: its name and the facts about it, then its path and the
    /// panes working in it. Pressing it opens it. One of a project that could
    /// not be read recedes to its name, path and panes: the rest is what the
    /// last read found, and nothing brings it up to date.
    fn worktree(
        &self,
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
    ) -> Element<'a, Action> {
        let primary = project.is_primary_worktree(&worktree.path);
        let deletion = worktree.deletion.as_ref();
        let deleting = deletion == Some(&RowDeletion::Deleting);
        let unreadable = project.read_failure().is_some();
        let indicators = if unreadable {
            crate::sidebar::WorktreeIndicators::default()
        } else {
            crate::sidebar::worktree_indicators(worktree)
        };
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
                pr.state_words().into_owned(),
            )
        } else {
            let icon = if primary {
                Icon::Branch
            } else {
                Icon::Worktree
            };
            if unreadable {
                crate::work_ui::sized_glyph(icon, design::muted_icon_color, design::ROW_ICON_SIZE)
            } else {
                widget::icon(icon.handle())
                    .size(design::ROW_ICON_SIZE)
                    .into()
            }
        };
        let mut marks: Vec<Element<'a, Action>> = Vec::new();
        let current = self.current == Some((project.id, worktree.id));
        if primary {
            marks.push(mark(Icon::Home, "Main checkout"));
        }
        if current {
            marks.push(crate::interaction::tooltip(
                badge("Current", Tone::Themed(design::accent_color)),
                "The worktree of the pane you were last in",
            ));
        }
        if worktree.detached {
            marks.push(mark(Icon::Info, "Detached HEAD"));
        }
        if worktree.locked {
            marks.push(mark(Icon::Lock, "Locked worktree"));
        }
        let mut label = crate::ui_controls::FadeText::heading(worktree.label());
        if unreadable {
            label = label.class(cosmic::theme::Text::Custom(design::muted_text));
        }
        let branch: Element<'a, Action> = if marks.is_empty() {
            label.into()
        } else {
            crate::ui_controls::trailing(
                label,
                widget::row::with_children(marks)
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                space::S,
            )
        };
        let mut identity = vec![glyph, branch];
        if let Some(pr) = indicators.pull_request {
            identity.push(
                crate::ui_controls::fade_text(format!("#{} {}", pr.number, pr.title))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        // Keep the worktree's facts and actions pinned at the trailing edge
        // even when a long branch name fills a narrow pane.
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
        if !unreadable {
            title.extend(self.facts(worktree, &indicators));
        }
        title.push(self.worktree_menu(project, worktree, primary));

        let mut second: Vec<Element<'a, Action>> = Vec::new();
        if let Some(path) = worktree_path_label(project, worktree) {
            second.push(
                crate::ui_controls::fade_text(path)
                    .edge(crate::ui_controls::FadeEdge::Start)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        if let Some(candidate) = self.state.candidates.get(&worktree.path) {
            second.push(self.candidate(candidate));
        }
        match deletion {
            Some(RowDeletion::Deleting) => second.push(
                design::caption("Deleting…")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ),
            Some(RowDeletion::Failed {
                can_keep, review, ..
            }) => {
                let (said, tone, again, keep) = if *review {
                    (
                        "Not deleted",
                        design::warning_color as fn(&_) -> _,
                        "Review again",
                        "Keep the worktree",
                    )
                } else {
                    (
                        "Delete failed",
                        design::destructive_color as fn(&_) -> _,
                        "Retry delete",
                        "Keep the worktree and dismiss the failed deletion",
                    )
                };
                second.push(badge(said, Tone::Themed(tone)));
                second.push(
                    crate::ui_controls::button::secondary(again)
                        .on_press_maybe(
                            self.sidebar(SidebarAction::RetryWorktreeDeletion {
                                project_id: project.id,
                                worktree_id: worktree.id,
                            })
                            .filter(|_| !unreadable),
                        )
                        .into(),
                );
                if *can_keep {
                    second.push(
                        icon_button(Icon::Close, keep)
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
        let mut details: Vec<Element<'a, Action>> = Vec::new();
        if !second.is_empty() {
            details.push(
                widget::row::with_children(second)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            );
        }
        if let Some(RowDeletion::Failed { reason, review, .. }) = deletion {
            let said = design::caption(reason.to_string())
                .class(cosmic::theme::Text::Custom(if *review {
                    design::warning_text
                } else {
                    design::destructive_text
                }))
                .width(Length::Fill);
            let id = worktree.id;
            details.push(self.reason(said, (id, reason.clone()), Action::DeletionReasonShown(id)));
        }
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
        let mut rows = vec![
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        if !details.is_empty() {
            rows.push(
                widget::container(widget::column::with_children(details).spacing(space::XXS))
                    .padding(Padding::ZERO.left(design::list::TEXT_INDENT))
                    .into(),
            );
        }
        let lines = widget::column::with_children(rows).spacing(space::XS);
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
                unreadable,
            ))
            .id(menu.row_id())
            .class(crate::work_ui::card_style(selected))
            .padding([space::XS + space::XXS, ROW_INSET])
            .width(Length::Fill)
            .on_press_maybe(open.and_then(|open| self.sidebar(open)));
        let offers = !self.modal_open && !deleting;
        crate::interaction::row_menu(button, offers.then_some(Action::RowMenu(menu)))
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
        crate::interaction::tooltip_described(
            button,
            format!("{state} candidate: {}", candidate.title),
            state,
        )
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
                format!("Show fewer chats and terminals in {place}"),
                false,
            ));
        } else if !hidden.is_empty() {
            let mut name = format!("Show all {} sessions in {place}", sessions.len());
            let waiting = hidden.iter().filter(|s| s.state.waits_on_user()).count();
            let running = hidden
                .iter()
                .filter(|s| {
                    matches!(
                        s.state,
                        AgentState::Agent(
                            Standing::Working | Standing::Stopping | Standing::Starting
                        )
                    )
                })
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
        let mark = match session.state {
            AgentState::Agent(standing) => AttentionState::of_standing(standing),
            AgentState::Shell | AgentState::Setup(_) => None,
        };
        // What it is leads, and how it stands ends the line, as on a sidebar
        // row.
        let mut content: Vec<Element<'a, Action>> = Vec::with_capacity(4);
        content.push(
            widget::icon(session.provider.map_or_else(
                || Icon::Terminal.handle(),
                crate::ui_controls::provider_icon,
            ))
            .size(design::COMPACT_ICON_SIZE)
            .into(),
        );
        let mut description = session.title.clone();
        if let Some(provider) = session.provider
            && !session.title.eq_ignore_ascii_case(provider.label())
        {
            description.push_str(", ");
            description.push_str(provider.label());
        }
        description.push_str(", ");
        description.push_str(&session.state.label());
        if session.panes > 1 {
            description.push_str(&format!(", {} panes here", session.panes));
        }
        // Every session is as wide as the others, so a long title fades
        // at the same length as its neighbours'.
        content.push(
            crate::ui_controls::FadeText::caption(match session.state {
                AgentState::Setup(setup) => setup.words(),
                _ => session.title.as_str(),
            })
            .width(Length::Fill)
            .into(),
        );
        if session.panes > 1 {
            content.push(
                design::caption(format!("×{}", session.panes))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        content.extend(match session.state {
            AgentState::Setup(setup) => Some(setup.mark()),
            _ => mark.map(|mark| crate::sidebar::attention_mark(mark, design::COMPACT_ICON_SIZE)),
        });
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
        widget::container(crate::interaction::tooltip_described(
            button,
            description,
            "",
        ))
        .width(Length::Fill)
        .max_width(SESSION_WIDTH)
        .into()
    }

    /// The way to start a worktree from this checkout's branch, greyed with a
    /// reason when `HEAD` is detached or unborn.
    fn new_worktree_from_branch_item(
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
    ) -> Element<'a, Action> {
        let branch = worktree.branch.as_deref().filter(|_| !worktree.detached);
        let title = "New worktree from this branch…";
        let press = Action::Sidebar(SidebarAction::ProjectCommand {
            project_id: project.id,
            worktree_id: Some(worktree.id),
            command: ProjectCommand::NewWorktreeFromBranch,
        });
        let (detail, name, action) = match branch {
            None => {
                let reason = "Detached HEAD has no branch";
                (reason.to_owned(), format!("{title}. {reason}"), None)
            }
            Some(_) if worktree.unborn => {
                let reason = "Commit something first";
                (reason.to_owned(), format!("{title}. {reason}"), None)
            }
            Some(branch) => (
                format!("Starting at {branch}"),
                title.to_owned(),
                Some(press.clone()),
            ),
        };
        popover_item(Icon::WorktreeAdd.handle(), title, detail, press)
            .name(name)
            .on_press_maybe(action)
            .into()
    }

    /// The way to a worktree's pull request, or to creating one, which is
    /// greyed with its reason while GitHub refuses it. A pull request already
    /// known opens either way.
    fn pull_request_item(
        &self,
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
    ) -> Option<Element<'a, Action>> {
        let offer = project.github_offer();
        if offer == GitHubOffer::Absent {
            return None;
        }
        let known = worktree.pull_request();
        let refusal = offer.refusal(self.device).filter(|_| known.is_none());
        let detached = known.is_none() && (worktree.detached || worktree.branch.is_none());
        let title = if known.is_some() {
            "Open pull request"
        } else {
            "Create pull request…"
        };
        let blocked = refusal
            .as_deref()
            .or_else(|| detached.then_some("Detached HEAD has no branch"));
        let name = match blocked {
            Some(reason) => format!("{title}. {reason}"),
            None => title.to_owned(),
        };
        let pressable = blocked.is_none();
        let detail = blocked
            .map(str::to_owned)
            .unwrap_or_else(|| known.map_or_else(String::new, |pr| format!("#{}", pr.number)));
        let press = Action::Sidebar(SidebarAction::ProjectCommand {
            project_id: project.id,
            worktree_id: Some(worktree.id),
            command: ProjectCommand::PullRequest,
        });
        Some(
            popover_item(Icon::PullRequest.handle(), title, detail, press.clone())
                .name(name)
                .on_press_maybe(pressable.then_some(press))
                .into(),
        )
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
            .id(menu.actions_id())
            .selected(open)
            .on_press_maybe(
                self.gated(Action::Menu((!open).then_some(menu)))
                    .filter(|_| !deleting),
            );
        let content = (open && !self.modal_open && !deleting).then(|| {
            pointer_moves_focus(
                widget::column::with_children(self.worktree_items(project, worktree, primary))
                    .width(MENU_WIDTH),
            )
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            self.menu_close(menu),
        )
    }

    /// What a checkout's menu offers. One of a project that could not be read
    /// keeps the way to its panes and what its row says, since the rest works
    /// in the checkout or on its repository.
    fn worktree_items(
        &self,
        project: &'a SidebarProject,
        worktree: &'a SidebarWorktree,
        primary: bool,
    ) -> Vec<Element<'a, Action>> {
        let unreadable = project.read_failure().is_some();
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
                "",
                Action::Sidebar(SidebarAction::ActivateRow(Activation::open(
                    Current::Worktree(project, worktree),
                ))),
            )
            .into(),
        ];
        if !unreadable {
            items.push(
                popover_item(
                    Icon::Chat.handle(),
                    "New chat here",
                    "",
                    command(ProjectCommand::NewChannel),
                )
                .into(),
            );
            items.push(
                popover_item(
                    Icon::Terminal.handle(),
                    "New terminal here",
                    "",
                    command(ProjectCommand::NewTerminal),
                )
                .into(),
            );
        }
        items.push(design::horizontal_rule());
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
        if unreadable {
            return items;
        }
        if git {
            items.push(Self::new_worktree_from_branch_item(project, worktree));
            items.extend(self.pull_request_item(project, worktree));
        }
        items.push(self.reveal_item(command(ProjectCommand::Reveal)));
        items.extend(self.editor_items(command));
        // The main checkout is where work lands, not work to take further.
        if git && !primary && self.state.steward_queue {
            items.push(design::horizontal_rule());
            for mode in [Mode::Soft, Mode::Merge] {
                items.push(
                    popover_item(
                        crate::steward_ui::mode_icon(mode).handle(),
                        mode.label(),
                        crate::steward_ui::mode_detail(mode),
                        command(ProjectCommand::Steward(mode)),
                    )
                    .into(),
                );
            }
        }
        if git {
            items.push(design::horizontal_rule());
            let refusal = primary.then_some("The main checkout is the repository itself");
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
                        ""
                    }),
                    command(ProjectCommand::Delete),
                )
                .on_press_maybe(refusal.is_none().then(|| command(ProjectCommand::Delete)))
                .into(),
            );
        }
        items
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

/// How many checkouts the project lists, the main one included, as
/// `git worktree list` counts them.
fn worktree_count(project: &SidebarProject) -> String {
    match project.worktrees.len() {
        1 => "1 worktree".to_owned(),
        count => format!("{count} worktrees"),
    }
}

/// The path caption shown on a worktree row, or `None` when the project
/// heading's path and the worktree's own branch already tell the reader where
/// it lives.
fn worktree_path_label(project: &SidebarProject, worktree: &SidebarWorktree) -> Option<String> {
    let folder = project.folder();
    if worktree.path == folder {
        return None;
    }
    if let Ok(relative) = worktree.path.strip_prefix(folder) {
        if let Ok(rest) = relative.strip_prefix(".worktrees") {
            let label = worktree.label();
            let slug = label.replace('/', "-");
            if rest == std::path::Path::new(label) || rest == std::path::Path::new(&slug) {
                return None;
            }
        }
        return Some(relative.display().to_string());
    }
    Some(crate::ui_controls::display_path(&worktree.path).into_owned())
}

#[cfg(test)]
mod tests;
