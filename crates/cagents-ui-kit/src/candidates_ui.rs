//! The Candidates view of the Work pane: the work agents filed for review
//! before it becomes a pull request, listed as a forge lists pull requests,
//! and each one's page, where the user reads what changed, tells the agent
//! what to do next, and opens the pull request or dismisses the candidate.
//!
//! The daemon owns candidates; this view only reads and asks. Every read and
//! every Git command runs where the application sends it, off the update
//! thread, and comes back as an [`Action`]: the view never blocks to learn
//! anything. A list row's facts that the daemon does not keep, such as the
//! pull request its worktree has, come from the window's own project model,
//! as the Worktrees view's do.

pub mod git;
pub mod page;
pub mod selection;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

pub use page::{COMPOSER_ID, Destination, Draft, Outgoing, Page, PageTab, TIMELINE_PAGE};
pub use selection::Selection;

use crate::{
    agent::{ActivityState, Provider},
    candidates::{Candidate, CandidateId, Revision, State as CandidateState, StewardMode},
    design::{self, Tone, space},
    live_read::{LiveRead, Ticket},
    model::{ChannelId, TerminalId},
    settings::PullRequestFilter,
    sidebar::SidebarProject,
    ui_controls::{
        CheckState, Close, Icon, badge, field, icon_button, owned, placeholder,
        pointer_moves_focus, popover, popover_choice, popover_item,
        search_toggle::{Event as SearchEvent, Ids as SearchIds, SearchToggle},
    },
    work_ui::Layout,
};

/// The search button the filter opens from, and returns to.
pub const FILTER_TOGGLE_ID: &str = "candidates.filter.toggle";
/// The filter's field, while it is open.
pub const FILTER_ID: &str = "candidates.filter";
const FILTER: SearchIds = SearchIds {
    button: FILTER_TOGGLE_ID,
    field: FILTER_ID,
};
/// The scrolled list of candidates, which the keyboard walks.
pub const LIST_ID: &str = "candidates.list";
const PROJECT_CONTROL_ID: &str = "candidates.project";
const SORT_CONTROL_ID: &str = "candidates.sort";
const PULL_REQUESTS_CONTROL_ID: &str = "candidates.pull-requests";
const STEWARD_CONTROL_ID: &str = "candidates.steward";
const MENU_WIDTH: f32 = 300.0;
/// A row's height before it has been measured: title, then what names it.
const ROW_ESTIMATE: f32 = 56.0;
/// The most candidates the list reads, a page at a time.
pub const MAX_LISTED: usize = 1_000;
/// How often the list is checked while it, or a view linking to it, is on
/// screen. A check is one small revision request; the list itself is read
/// only when the revision moved. It matches how often the daemon looks at
/// the candidates' branches and sessions while someone asks.
pub const LIST_POLL: std::time::Duration = std::time::Duration::from_secs(10);

/// Which candidates the list shows, as a forge's Open and Closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    /// Waiting on the user, or queued for an agent to steward.
    #[default]
    Open,
    /// Promoted to a pull request, or dismissed.
    Closed,
}

impl Tab {
    pub fn admits(self, state: &CandidateState) -> bool {
        let open = matches!(state, CandidateState::Open | CandidateState::Queued { .. });
        match self {
            Self::Open => open,
            Self::Closed => !open,
        }
    }
}

/// The order the list shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sort {
    /// Newest filed first, which holds still while agents work.
    #[default]
    Newest,
    Oldest,
    /// Most recently changed first.
    Updated,
}

impl Sort {
    const ALL: [Self; 3] = [Self::Newest, Self::Oldest, Self::Updated];

    fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest",
            Self::Oldest => "Oldest",
            Self::Updated => "Recently updated",
        }
    }
}

/// A live agent session as the daemon's directory reports it, for naming a
/// candidate's author and saying whether anyone works on it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: TerminalId,
    pub lineage: TerminalId,
    pub title: Option<String>,
    pub provider: Option<Provider>,
    pub state: ActivityState,
    pub worktree: Option<PathBuf>,
    pub channel: Option<ChannelId>,
}

/// What an agent working on a candidate is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Waiting on the user, for permission, an answer or a plan's review.
    Waiting,
    Working,
    /// Doing nothing itself while something it left running goes on.
    Background,
}

/// Whether the user has seen a candidate as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// Never opened.
    New,
    /// Changed since the user last opened it.
    Updated,
    Current,
}

impl Seen {
    pub fn of(candidate: &Candidate) -> Self {
        match candidate.last_viewed_ms {
            None => Self::New,
            Some(viewed) if candidate.updated_ms > viewed => Self::Updated,
            Some(_) => Self::Current,
        }
    }
}

/// A pull request the window knows a candidate's worktree has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub state: Option<crate::sidebar::WorktreePullRequestState>,
}

/// What the window's project model says about candidates' places.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// Each project's name, by its key: its common Git directory.
    pub projects: HashMap<PathBuf, String>,
    /// The pull request each listed worktree has.
    pub pull_requests: HashMap<PathBuf, PullRequest>,
    /// Each channel's title.
    pub channels: HashMap<ChannelId, String>,
    /// The worktrees the window lists, which can be opened and deleted.
    pub worktrees: HashSet<PathBuf>,
}

impl Facts {
    /// Reads the facts from the window's projects.
    pub fn of(projects: &[SidebarProject]) -> Self {
        let mut facts = Self::default();
        for project in projects {
            facts
                .projects
                .insert(project.repository.clone(), project.name.clone());
            for worktree in &project.worktrees {
                facts.worktrees.insert(worktree.path.clone());
                if let Some(pull_request) = worktree.pull_request() {
                    facts.pull_requests.insert(
                        worktree.path.clone(),
                        PullRequest {
                            number: pull_request.number,
                            url: pull_request.url.to_string(),
                            state: pull_request.shown_state(),
                        },
                    );
                }
            }
            for channel in &project.channels {
                facts.channels.insert(channel.id, channel.title.clone());
            }
        }
        facts
    }

    /// The project's name, or its folder's when the window has not opened
    /// it.
    pub fn project_name<'a>(&'a self, project: &'a Path) -> std::borrow::Cow<'a, str> {
        if let Some(name) = self.projects.get(project) {
            return name.as_str().into();
        }
        let folder = if project.file_name().is_some_and(|name| name == ".git") {
            project.parent().unwrap_or(project)
        } else {
            project
        };
        folder
            .file_name()
            .map_or_else(|| folder.to_string_lossy(), |name| name.to_string_lossy())
    }
}

/// What a list read brings back.
#[derive(Debug, Clone)]
pub struct Listed {
    pub candidates: Vec<Candidate>,
    pub sessions: Vec<Session>,
    /// Whether there were more than [`MAX_LISTED`].
    pub truncated: bool,
    /// The daemon's revision of the candidates, read before the pages, or
    /// `None` from a daemon that keeps none.
    pub revision: Option<Revision>,
}

/// The list's read, which is checked against the daemon's revision first.
#[derive(Debug)]
struct ListRead(LiveRead<Revision>);

impl Default for ListRead {
    fn default() -> Self {
        Self(LiveRead::new(LIST_POLL))
    }
}

impl std::ops::Deref for ListRead {
    type Target = LiveRead<Revision>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ListRead {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// What the person asked to happen to every selected candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bulk {
    /// Queue each open candidate for the steward automation.
    Steward(StewardMode),
    /// Dismiss each open candidate, deleting its worktree too when asked.
    Dismiss { delete_worktrees: bool },
}

/// Each candidate a bulk action reached, and how it came out.
pub type BulkResults = Vec<(CandidateId, Result<Box<Candidate>, String>)>;

#[derive(Debug, Clone)]
pub enum Action {
    /// The filter; [`SearchEvent::Open`] is also Find in pane.
    Filter(SearchEvent),
    Tab(Tab),
    ProjectMenu(bool),
    Project(Option<PathBuf>),
    SortMenu(bool),
    Sort(Sort),
    PullRequestMenu(bool),
    PullRequests(PullRequestFilter),
    /// Escape closed an open menu: focus goes back to what opened it.
    Dismiss(widget::Id),
    /// Shows one of the pane's other views instead.
    Layout(Layout),
    /// Reads the list and the open page again now: Try again, or a change
    /// made here that they should show.
    Refresh,
    /// Reads the list and the open page when each is due: their schedule.
    Tick,
    /// The answer to a list read: `None` when the revision it checked
    /// first was the one the list shown was read at.
    Listed(Ticket, Result<Option<Listed>, String>),
    Stats(Vec<(CandidateId, git::Stat)>),
    /// The keyboard moves through the list, by this many rows.
    Step(isize),
    /// Opens the candidate under the keyboard.
    OpenCurrent,
    Open(CandidateId),
    /// A row was clicked: it opens, or with Ctrl or Shift held, selects.
    Click(CandidateId),
    /// A row's checkbox: adds the row to the selection or takes it out.
    Check(CandidateId),
    /// Selects the row under the keyboard, or takes it out.
    ToggleCurrent,
    /// Moves the keyboard by this many rows, selecting as it goes.
    Extend(isize),
    /// Selects every candidate the list shows.
    SelectAll,
    ClearSelection,
    StewardMenu(bool),
    /// Queues the selected open candidates for stewarding.
    Steward(StewardMode),
    /// Asks to dismiss the selected open candidates.
    DismissSelected,
    /// The person confirmed dismissing these candidates.
    DismissConfirmed {
        ids: Vec<CandidateId>,
        delete_worktrees: bool,
    },
    /// The daemon's answers to a bulk action.
    Changed(Bulk, BulkResults),
    /// Back to the list from a candidate's page.
    Back,
    /// What only a candidate's page does.
    Page(page::Action),
    /// The application's answer to an effect of the page opened as this
    /// visit. A page closed or replaced since never sees it, so a slow read
    /// cannot land on another page.
    Answer(u64, page::Action),
}

impl Action {
    /// Whether this only closes an open menu, which nothing ever needs to
    /// refuse.
    pub fn closes_menu(&self) -> bool {
        matches!(
            self,
            Self::ProjectMenu(false)
                | Self::SortMenu(false)
                | Self::PullRequestMenu(false)
                | Self::StewardMenu(false)
                | Self::Dismiss(_)
        ) || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.closes_menu())
    }

    /// Whether this is a reply from work the application carried out, which
    /// a dialog never blocks.
    pub fn is_reply(&self) -> bool {
        matches!(
            self,
            Self::Listed(..) | Self::Stats(_) | Self::Answer(..) | Self::Changed(..)
        ) || matches!(self, Self::Page(action) if action.is_reply())
    }

    /// Whether this answers a change the person asked for, such as a
    /// dismissal, rather than a read. What it still owes them, such as
    /// deleting a dismissed candidate's worktree or saying a dismissal
    /// failed, follows even once the view that asked is gone.
    pub fn answers_change(&self) -> bool {
        matches!(self, Self::Changed(..))
            || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.answers_change())
    }
}

/// What only the application can do for this view.
#[derive(Debug, Clone)]
pub enum Effect {
    Focus(widget::Id),
    /// Hand the keyboard back to this control, which opened a popover just
    /// dismissed, as [`crate::ui_controls::return_focus`] does.
    ReturnFocus(widget::Id),
    /// Focus this control and scroll the list to show it.
    Reveal(widget::Id),
    Layout(Layout),
    /// Remember the pull request filter, which the Worktrees view shares.
    SavePullRequestFilter(PullRequestFilter),
    /// Read the daemon's revision of the candidates and, unless it is the
    /// one given, every candidate, a page at a time, and the live sessions,
    /// then answer [`Action::Listed`] with this ticket.
    List(Ticket, Option<Revision>),
    /// Count each candidate's changed lines, answering [`Action::Stats`].
    Stats(Vec<git::StatRequest>),
    /// What only a candidate's page asks for.
    Page(page::Effect),
    /// Queue each candidate for stewarding, answering [`Action::Changed`].
    Queue {
        ids: Vec<CandidateId>,
        mode: StewardMode,
    },
    /// Ask the person to confirm dismissing these, with what goes with them,
    /// answering [`Action::DismissConfirmed`].
    ConfirmDismiss(Vec<Candidate>),
    /// Dismiss each candidate, answering [`Action::Changed`].
    Discard {
        ids: Vec<CandidateId>,
        delete_worktrees: bool,
    },
    /// Delete the worktrees the confirmation named for these candidates,
    /// now dismissed, then say how the dismissal went: `text`, and whatever
    /// the deletions add to it, with `details` as [`Effect::Notice`] has.
    DeleteWorktrees {
        dismissed: Vec<CandidateId>,
        text: String,
        details: Option<String>,
        warning: bool,
    },
    /// Say how an action went: `text`, with the failing request's own
    /// report, if any, as `details` beneath it.
    Notice {
        text: String,
        details: Option<String>,
        warning: bool,
    },
}

#[derive(Debug, Default)]
pub struct State {
    filter: SearchToggle,
    tab: Tab,
    project: Option<PathBuf>,
    sort: Sort,
    pull_requests: PullRequestFilter,
    /// The open menu: its opener's identity.
    menu: Option<&'static str>,
    candidates: Vec<Candidate>,
    /// The list's read: in flight, when it last succeeded, and why it last
    /// failed while the list shown is what was read before.
    list: ListRead,
    truncated: bool,
    sessions: Vec<Session>,
    activity: HashMap<CandidateId, Activity>,
    stats: HashMap<CandidateId, (git::Tips, git::DiffStat)>,
    /// Candidates whose branch or base no longer resolves.
    unresolved: HashSet<CandidateId>,
    /// Whether a stats read is in flight; another waits for it.
    counting: bool,
    facts: Facts,
    /// The facts' projects revision, so they are read again only when the
    /// projects change.
    facts_revision: Option<u64>,
    /// Each candidate's searchable text, lowercase, by position.
    search: Vec<String>,
    /// The rows shown, as positions in `candidates`.
    rows: Vec<usize>,
    /// How many candidates each tab holds under the other filters.
    counts: [usize; 2],
    /// The shown rows' candidates, in order, for ranges and select all.
    row_ids: Vec<CandidateId>,
    /// The row the keyboard is on.
    cursor: Option<CandidateId>,
    /// The candidates picked to act on together.
    selection: Selection,
    /// The bulk action the daemon is carrying out, if any; another waits.
    bulk: Option<Bulk>,
    /// The keyboard's modifiers as a row is clicked, which the application
    /// tracks for the window.
    modifiers: iced::keyboard::Modifiers,
    page: Option<Page>,
    /// Counts the pages opened, naming the one shown for its answers.
    visit: u64,
    /// What was written on each candidate's page and not sent, while the
    /// page is not shown.
    unsent: HashMap<CandidateId, page::Unsent>,
    /// Whether the window can read the candidates' Git repositories: not
    /// while it shows another device's projects.
    local: bool,
    now_ms: u64,
    /// The window's syntax theme, which a page colours its diffs in.
    theme: crate::settings::SyntaxTheme,
}

impl State {
    /// Forgets the view when the pane closes; the filters it was left with
    /// stay, as the board's do.
    pub fn reset(&mut self) {
        self.leave_page();
        let unsent = std::mem::take(&mut self.unsent);
        // Answers to a read from before stay outdated.
        let mut list = std::mem::take(&mut self.list);
        list.forget();
        let (tab, project, sort, pull_requests, local, theme) = (
            self.tab,
            self.project.take(),
            self.sort,
            self.pull_requests,
            self.local,
            self.theme,
        );
        *self = Self {
            tab,
            project,
            sort,
            pull_requests,
            local,
            theme,
            list,
            // Answers to the pages of before name visits that stay outdated.
            visit: self.visit,
            unsent,
            ..Self::default()
        };
    }

    /// The window's syntax theme, for the open page's diffs and code.
    pub fn set_theme(&mut self, theme: crate::settings::SyntaxTheme) -> Vec<Effect> {
        self.theme = theme;
        self.page
            .as_mut()
            .map(|page| page.set_theme(theme))
            .unwrap_or_default()
            .into_iter()
            .map(Effect::Page)
            .collect()
    }

    /// Whether the filter shows as a field rather than its button.
    pub fn filter_shown(&self) -> bool {
        self.filter.shown()
    }

    /// Folds an empty filter whose field went away with the pane's view.
    pub fn fold_filter(&mut self) {
        self.filter.fold();
    }

    pub fn page(&self) -> Option<&Page> {
        self.page.as_ref()
    }

    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// The candidate a channel or session is about, among those listed.
    pub fn by_worktree(&self, worktree: &Path) -> Option<&Candidate> {
        self.candidates
            .iter()
            .filter(|candidate| candidate.worktree == worktree)
            .max_by_key(|candidate| (Tab::Open.admits(&candidate.state), candidate.created_ms))
    }

    /// The rows shown, in order.
    pub fn shown(&self) -> impl Iterator<Item = &Candidate> {
        self.rows.iter().map(|index| &self.candidates[*index])
    }

    pub fn set_pull_request_filter(&mut self, filter: PullRequestFilter) {
        if self.pull_requests != filter {
            self.pull_requests = filter;
            self.relist();
        }
    }

    /// Whether Git reads run on this computer, where the candidates are.
    pub fn set_local(&mut self, local: bool) {
        self.local = local;
    }

    /// Takes the window's facts about projects again when they changed.
    pub fn refresh(&mut self, revision: u64, projects: &[SidebarProject]) {
        if self.facts_revision == Some(revision) {
            return;
        }
        self.facts_revision = Some(revision);
        let facts = Facts::of(projects);
        if facts != self.facts {
            self.facts = facts;
            self.relist();
        }
    }

    pub fn facts(&self) -> &Facts {
        &self.facts
    }

    /// What the view needs read when it is shown: the list, and when
    /// `include_page` is true, the open page's candidate.
    pub fn shown_again(&mut self, include_page: bool) -> Vec<Effect> {
        let mut effects: Vec<Effect> = self.read().into_iter().collect();
        if include_page && let Some(page) = &mut self.page {
            effects.extend(page.refresh().into_iter().map(Effect::Page));
        }
        effects
    }

    /// A list read, unless one is in flight.
    fn read(&mut self) -> Option<Effect> {
        let ticket = self.list.start()?;
        Some(Effect::List(
            ticket,
            self.list.revision(std::time::Instant::now()).copied(),
        ))
    }

    /// A list read, when none is in flight and one is due: the list's
    /// schedule, a view coming back into view, or a view elsewhere in the
    /// window that links to candidates without showing this one.
    pub fn freshen(&mut self) -> Option<Effect> {
        if self.list.due(std::time::Instant::now()) {
            self.read()
        } else {
            None
        }
    }

    /// A read of the open page, when one is due.
    pub fn freshen_page(&mut self) -> Vec<Effect> {
        self.page
            .as_mut()
            .map(Page::freshen)
            .unwrap_or_default()
            .into_iter()
            .map(Effect::Page)
            .collect()
    }

    /// Owes the list and the open page a read regardless of age: the daemon
    /// answers again after an outage, or the computer woke, and either may
    /// have changed meanwhile.
    pub fn owe(&mut self) {
        let now = std::time::Instant::now();
        self.list.owe(now);
        if let Some(page) = &mut self.page {
            page.owe(now);
        }
    }

    /// Whether the list owes a read regardless of age.
    pub fn list_owed(&self) -> bool {
        self.list.owed()
    }

    /// Whether the open page owes a read regardless of age.
    pub fn page_owed(&self) -> bool {
        self.page.as_ref().is_some_and(Page::owed)
    }

    /// When the list's next read falls due, while none is in flight.
    pub fn list_due_at(&self) -> Option<std::time::Instant> {
        self.list.next()
    }

    /// When the open page's next read falls due, while none is in flight.
    pub fn page_due_at(&self) -> Option<std::time::Instant> {
        self.page.as_ref().and_then(Page::due_at)
    }

    /// Whether a list read is in flight.
    pub fn reading(&self) -> bool {
        self.list.reading()
    }

    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        self.now_ms = now_ms();
        match action {
            Action::Filter(event) => {
                if matches!(event, SearchEvent::Open | SearchEvent::Input(_)) {
                    self.menu = None;
                }
                let focus = self.filter.update(event, FILTER);
                self.relist();
                focus.map(Effect::Focus).into_iter().collect()
            }
            Action::Tab(tab) => {
                self.tab = tab;
                self.relist();
                // Closed candidates are counted once they are shown.
                self.count()
            }
            Action::ProjectMenu(open) => self.toggle(PROJECT_CONTROL_ID, open),
            Action::SortMenu(open) => self.toggle(SORT_CONTROL_ID, open),
            Action::PullRequestMenu(open) => self.toggle(PULL_REQUESTS_CONTROL_ID, open),
            Action::Project(project) => {
                self.menu = None;
                self.project = project;
                self.relist();
                Vec::new()
            }
            Action::Sort(sort) => {
                self.menu = None;
                self.sort = sort;
                self.relist();
                Vec::new()
            }
            Action::PullRequests(filter) => {
                self.menu = None;
                self.set_pull_request_filter(filter);
                vec![Effect::SavePullRequestFilter(filter)]
            }
            Action::Dismiss(opener) => {
                let page = self
                    .page
                    .as_mut()
                    .map(|page| page.dismiss())
                    .unwrap_or_default();
                if self.menu.take().is_some() || page {
                    vec![Effect::ReturnFocus(opener)]
                } else {
                    Vec::new()
                }
            }
            Action::Layout(layout) => vec![Effect::Layout(layout)],
            Action::Refresh => {
                // A read in flight may predate what this is to show.
                self.list.owe(std::time::Instant::now());
                self.shown_again(true)
            }
            Action::Tick => {
                let mut effects: Vec<Effect> = self.freshen().into_iter().collect();
                effects.extend(self.freshen_page());
                effects
            }
            Action::Listed(ticket, result) => {
                match self.list.finish(ticket, std::time::Instant::now(), result) {
                    Some(Some(listed)) => {
                        self.list
                            .set_revision(listed.revision, std::time::Instant::now());
                        self.truncated = listed.truncated;
                        self.take(listed.candidates, listed.sessions);
                        self.count()
                    }
                    // Unchanged since the list shown: every row's branch
                    // tips are checked again, and a row whose tips moved,
                    // or whose count failed, is counted again.
                    Some(None) => self.count(),
                    // Failed, which keeps the list shown and says so.
                    None => Vec::new(),
                }
            }
            Action::Stats(stats) => {
                self.counting = false;
                for (id, stat) in stats {
                    match stat {
                        git::Stat::Counted(tips, stat) => {
                            self.unresolved.remove(&id);
                            self.stats.insert(id, (tips, stat));
                        }
                        git::Stat::Unchanged => {}
                        git::Stat::Missing => {
                            self.stats.remove(&id);
                            self.unresolved.insert(id);
                        }
                    }
                }
                Vec::new()
            }
            Action::Step(step) => self.step(step),
            Action::OpenCurrent => match self.cursor.or_else(|| self.first()) {
                Some(id) => self.open(id),
                None => Vec::new(),
            },
            Action::Open(id) => self.open(id),
            Action::Click(id) => self.click(id),
            Action::Check(id) => {
                // The keyboard carries on from the row checked, so a later
                // Shift+j extends from where the mouse left off.
                self.cursor = Some(id);
                self.selection.toggle(id);
                Vec::new()
            }
            Action::ToggleCurrent => {
                if self.page.is_some() {
                    return Vec::new();
                }
                let Some(id) = self.cursor.or_else(|| self.first()) else {
                    return Vec::new();
                };
                self.cursor = Some(id);
                self.selection.toggle(id);
                vec![Effect::Reveal(row_id(id))]
            }
            Action::Extend(step) => self.extend(step),
            Action::SelectAll => {
                self.selection.all(&self.row_ids);
                Vec::new()
            }
            Action::ClearSelection => {
                self.selection.clear();
                self.menu = None;
                Vec::new()
            }
            Action::StewardMenu(open) => self.toggle(STEWARD_CONTROL_ID, open),
            Action::Steward(mode) => {
                self.menu = None;
                let ids = self.steward_targets();
                if self.bulk.is_some() || ids.is_empty() {
                    return Vec::new();
                }
                self.bulk = Some(Bulk::Steward(mode));
                vec![Effect::Queue { ids, mode }]
            }
            Action::DismissSelected => {
                self.menu = None;
                let targets: Vec<_> = self
                    .dismiss_targets()
                    .into_iter()
                    .filter_map(|id| self.candidate(id).cloned())
                    .collect();
                if self.bulk.is_some() || targets.is_empty() {
                    return Vec::new();
                }
                vec![Effect::ConfirmDismiss(targets)]
            }
            Action::DismissConfirmed {
                ids,
                delete_worktrees,
            } => {
                if self.bulk.is_some() || ids.is_empty() {
                    return Vec::new();
                }
                self.bulk = Some(Bulk::Dismiss { delete_worktrees });
                vec![Effect::Discard {
                    ids,
                    delete_worktrees,
                }]
            }
            Action::Changed(bulk, results) => self.changed(bulk, results),
            Action::Back | Action::Page(page::Action::Back) => {
                let Some(page) = self.leave_page() else {
                    return Vec::new();
                };
                // The keyboard returns to the row it left.
                self.cursor = Some(page.id());
                vec![Effect::Reveal(row_id(page.id()))]
            }
            Action::Answer(visit, action) => {
                if self.page_visit() == Some(visit) {
                    return self.update(Action::Page(action));
                }
                // The page that asked is gone. Only what the person asked to
                // happen beyond it still does: the worktree a dismissal was
                // to delete, or word that the dismissal or feedback failed.
                match action {
                    page::Action::Discarded(true, Ok(candidate)) if !candidate.worktree_gone => {
                        vec![Effect::Page(page::Effect::DeleteWorktree(
                            candidate.worktree,
                        ))]
                    }
                    page::Action::Discarded(_, Err(error)) => vec![Effect::Notice {
                        text: "The candidate couldn’t be dismissed.".to_owned(),
                        details: Some(crate::design::failure_cause(&error).to_owned()),
                        warning: true,
                    }],
                    page::Action::Sent(_, Err(error)) => vec![Effect::Notice {
                        text: "Your feedback couldn’t be sent.".to_owned(),
                        details: Some(crate::design::failure_cause(&error).to_owned()),
                        warning: true,
                    }],
                    _ => Vec::new(),
                }
            }
            Action::Page(action) => {
                let Some(page) = &mut self.page else {
                    return Vec::new();
                };
                let effects = page.update(action, self.local);
                // The page's candidate is the list's, newer.
                if let Some(candidate) = page.candidate()
                    && let Some(listed) = self
                        .candidates
                        .iter_mut()
                        .find(|listed| listed.id == candidate.id)
                    && *listed != *candidate
                {
                    *listed = candidate.clone();
                    self.relist();
                }
                let sessions = self.page.as_ref().and_then(Page::sessions_changed);
                if let Some(sessions) = sessions {
                    self.sessions = sessions;
                    self.derive_activity();
                }
                effects.into_iter().map(Effect::Page).collect()
            }
        }
    }

    fn toggle(&mut self, menu: &'static str, open: bool) -> Vec<Effect> {
        self.menu = open.then_some(menu);
        Vec::new()
    }

    /// Takes the page shown, keeping what was written on it and not sent.
    fn leave_page(&mut self) -> Option<Page> {
        let mut page = self.page.take()?;
        if let Some(unsent) = page.take_unsent() {
            self.unsent.insert(page.id(), unsent);
        }
        Some(page)
    }

    fn open(&mut self, id: CandidateId) -> Vec<Effect> {
        self.leave_page();
        self.menu = None;
        self.cursor = Some(id);
        self.selection.anchor_at(id);
        let candidate = self.candidates.iter().find(|candidate| candidate.id == id);
        let mut page = Page::new(id, candidate.cloned(), self.sessions.clone());
        if let Some(unsent) = self.unsent.remove(&id) {
            page.restore(unsent);
        }
        let mut effects = page.set_theme(self.theme);
        effects.extend(page.refresh());
        self.page = Some(page);
        self.visit = self.visit.wrapping_add(1);
        effects.into_iter().map(Effect::Page).collect()
    }

    /// The visit of the page shown, which its effects' answers name.
    pub fn page_visit(&self) -> Option<u64> {
        self.page.is_some().then_some(self.visit)
    }

    /// Opens a candidate's page whether or not the list has it yet, as a
    /// link from elsewhere in the window does.
    pub fn open_page(&mut self, id: CandidateId) -> Vec<Effect> {
        self.now_ms = now_ms();
        if self.page.as_ref().is_some_and(|page| page.id() == id) {
            return self
                .page
                .as_mut()
                .map(Page::refresh)
                .unwrap_or_default()
                .into_iter()
                .map(Effect::Page)
                .collect();
        }
        self.open(id)
    }

    fn first(&self) -> Option<CandidateId> {
        self.rows.first().map(|index| self.candidates[*index].id)
    }

    fn candidate(&self, id: CandidateId) -> Option<&Candidate> {
        self.candidates.iter().find(|candidate| candidate.id == id)
    }

    /// The keyboard's modifiers, which decide what a click on a row does.
    pub fn set_modifiers(&mut self, modifiers: iced::keyboard::Modifiers) {
        self.modifiers = modifiers;
    }

    /// A plain click opens the row; Ctrl adds or removes it, and Shift
    /// selects from the last row toggled or opened, as a file list does.
    fn click(&mut self, id: CandidateId) -> Vec<Effect> {
        let additive = self.modifiers.control() || self.modifiers.logo();
        if self.modifiers.shift() {
            self.selection.range(id, &self.row_ids, additive);
            self.cursor = Some(id);
            Vec::new()
        } else if additive {
            self.selection.toggle(id);
            self.cursor = Some(id);
            Vec::new()
        } else {
            self.open(id)
        }
    }

    /// Shift with j or k: the row the keyboard is on joins the selection,
    /// and so does each row it moves to.
    fn extend(&mut self, step: isize) -> Vec<Effect> {
        if self.page.is_some() || self.rows.is_empty() {
            return Vec::new();
        }
        let from = self.cursor.or_else(|| self.first());
        if let Some(from) = from {
            self.selection.insert(from);
        }
        let effects = if self.cursor.is_some() {
            self.step(step)
        } else {
            self.cursor = from;
            from.map(|id| vec![Effect::Reveal(row_id(id))])
                .unwrap_or_default()
        };
        if let Some(to) = self.cursor {
            self.selection.insert(to);
        }
        effects
    }

    /// The selection, in the list's order.
    pub fn selected(&self) -> Vec<CandidateId> {
        self.selection.ordered(&self.row_ids)
    }

    /// The selected candidates a steward can take: those open and not
    /// already queued.
    fn steward_targets(&self) -> Vec<CandidateId> {
        self.selected()
            .into_iter()
            .filter(|id| {
                self.candidate(*id)
                    .is_some_and(|candidate| candidate.state == CandidateState::Open)
            })
            .collect()
    }

    /// The selected candidates that can be dismissed: the open ones.
    fn dismiss_targets(&self) -> Vec<CandidateId> {
        self.selected()
            .into_iter()
            .filter(|id| {
                self.candidate(*id)
                    .is_some_and(|candidate| Tab::Open.admits(&candidate.state))
            })
            .collect()
    }

    /// Takes the daemon's answers to a bulk action: the candidates it
    /// changed leave the selection, and those it refused stay, so the
    /// person can try them again.
    fn changed(&mut self, bulk: Bulk, results: BulkResults) -> Vec<Effect> {
        self.bulk = None;
        let total = results.len();
        let mut dismissed = Vec::new();
        let mut refused = Vec::new();
        for (id, result) in results {
            match result {
                Ok(candidate) => {
                    self.selection.remove(id);
                    if matches!(
                        bulk,
                        Bulk::Dismiss {
                            delete_worktrees: true
                        }
                    ) && !candidate.worktree_gone
                    {
                        dismissed.push(id);
                    }
                    if let Some(listed) = self
                        .candidates
                        .iter_mut()
                        .find(|listed| listed.id == candidate.id)
                    {
                        *listed = *candidate;
                    }
                }
                Err(error) => {
                    let title = self
                        .candidate(id)
                        .map_or_else(|| "A candidate".to_owned(), |c| format!("“{}”", c.title));
                    refused.push((title, error));
                }
            }
        }
        self.relist();
        let done = total - refused.len();
        let text = match bulk {
            Bulk::Steward(mode) => {
                let how = match mode {
                    StewardMode::Soft => "for stewarding",
                    StewardMode::Merge => "for stewarding to merge",
                };
                if refused.is_empty() {
                    format!("Queued {} {how}", candidates(done))
                } else {
                    format!("Queued {done} of {} {how}", candidates(total))
                }
            }
            Bulk::Dismiss { delete_worktrees } => {
                let and = if delete_worktrees && !dismissed.is_empty() {
                    ", deleting their worktrees"
                } else {
                    ""
                };
                if refused.is_empty() {
                    format!("Dismissed {}{and}", candidates(done))
                } else {
                    format!("Dismissed {done} of {}{and}", candidates(total))
                }
            }
        };
        let warning = !refused.is_empty();
        // One reason is enough to act on; a whole list of them would bury
        // the notice, and the refused rows stay selected to look at. Its
        // sentence joins the summary, and any report it keeps goes beneath.
        let (text, details) = if let Some((title, error)) = refused.first() {
            let (reason, report) = crate::design::failure_parts(error);
            let text = match refused.len() {
                1 => format!("{text}. The other stays selected. {title}: {reason}"),
                others => format!(
                    "{text}. The rest stay selected. {title}: {}, and {} more",
                    reason.trim_end_matches('.'),
                    others - 1
                ),
            };
            (text, report.map(str::to_owned))
        } else {
            (text, None)
        };
        let mut effects = vec![if dismissed.is_empty() {
            Effect::Notice {
                text,
                details,
                warning,
            }
        } else {
            Effect::DeleteWorktrees {
                dismissed,
                text,
                details,
                warning,
            }
        }];
        // A list read that started before the batch finished would bring
        // back rows as they were; a new one supersedes it, and shows what
        // the daemon made of every row, including any whose answer was lost.
        self.list.cancel();
        effects.extend(self.read());
        effects
    }

    fn step(&mut self, step: isize) -> Vec<Effect> {
        if self.page.is_some() || self.rows.is_empty() {
            return Vec::new();
        }
        let at = self.cursor.and_then(|id| {
            self.rows
                .iter()
                .position(|index| self.candidates[*index].id == id)
        });
        let next = match at {
            None => 0,
            Some(at) => at
                .saturating_add_signed(step)
                .min(self.rows.len().saturating_sub(1)),
        };
        let id = self.candidates[self.rows[next]].id;
        self.cursor = Some(id);
        vec![Effect::Reveal(row_id(id))]
    }

    /// Replaces the listed candidates and sessions.
    fn take(&mut self, candidates: Vec<Candidate>, sessions: Vec<Session>) {
        self.candidates = candidates;
        self.sessions = sessions;
        if let Some(page) = &mut self.page {
            page.set_sessions(self.sessions.clone());
        }
        let ids: HashSet<_> = self
            .candidates
            .iter()
            .map(|candidate| candidate.id)
            .collect();
        self.stats.retain(|id, _| ids.contains(id));
        self.unresolved.retain(|id| ids.contains(id));
        self.search = self.candidates.iter().map(search_text).collect();
        self.derive_activity();
        self.relist();
    }

    fn derive_activity(&mut self) {
        self.activity = self
            .candidates
            .iter()
            .filter_map(|candidate| {
                activity(candidate, &self.sessions).map(|activity| (candidate.id, activity))
            })
            .collect();
    }

    /// Asks for the changed lines of the candidates shown that the view
    /// has not counted at their current tips.
    fn count(&mut self) -> Vec<Effect> {
        if !self.local || self.counting {
            return Vec::new();
        }
        let requests: Vec<_> = self
            .candidates
            .iter()
            .filter(|candidate| Tab::Open.admits(&candidate.state) || self.tab == Tab::Closed)
            .map(|candidate| {
                git::StatRequest::of(
                    candidate,
                    self.stats.get(&candidate.id).map(|(tips, _)| tips.clone()),
                )
            })
            .collect();
        if requests.is_empty() {
            return Vec::new();
        }
        self.counting = true;
        vec![Effect::Stats(requests)]
    }

    fn has_pull_request(&self, candidate: &Candidate) -> bool {
        matches!(candidate.state, CandidateState::Promoted { .. })
            || self.facts.pull_requests.contains_key(&candidate.worktree)
    }

    /// Lists the rows again from the candidates and the filters.
    fn relist(&mut self) {
        let query = self.filter.query().trim().to_lowercase();
        let mut counts = [0, 0];
        let mut rows = Vec::new();
        for (index, candidate) in self.candidates.iter().enumerate() {
            if self
                .project
                .as_ref()
                .is_some_and(|project| *project != candidate.project)
                || !self.pull_requests.admits(self.has_pull_request(candidate))
                || (!query.is_empty()
                    && !query
                        .split_whitespace()
                        .all(|word| self.search[index].contains(word)))
            {
                continue;
            }
            let open = Tab::Open.admits(&candidate.state);
            counts[usize::from(!open)] += 1;
            if self.tab.admits(&candidate.state) {
                rows.push(index);
            }
        }
        let candidates = &self.candidates;
        match self.sort {
            // The daemon lists newest filed first.
            Sort::Newest => {
                rows.sort_by_key(|index| std::cmp::Reverse(candidates[*index].created_ms))
            }
            Sort::Oldest => rows.sort_by_key(|index| candidates[*index].created_ms),
            Sort::Updated => {
                rows.sort_by_key(|index| std::cmp::Reverse(candidates[*index].updated_ms))
            }
        }
        self.row_ids = rows.iter().map(|index| candidates[*index].id).collect();
        self.rows = rows;
        self.counts = counts;
        if !self.selection.is_empty() {
            let shown: HashSet<_> = self.row_ids.iter().copied().collect();
            self.selection.retain(&shown);
        }
        // The Steward menu is the selection bar's; with nothing left
        // selected, the bar is gone, and an open menu would only hold the
        // list's keys.
        if self.selection.is_empty() && self.menu == Some(STEWARD_CONTROL_ID) {
            self.menu = None;
        }
        if self.cursor.is_some_and(|id| {
            !self
                .rows
                .iter()
                .any(|index| self.candidates[*index].id == id)
        }) && self.page.is_none()
        {
            self.cursor = None;
        }
    }

    /// The projects the candidates are in, named, with how many each has.
    fn projects(&self) -> Vec<(PathBuf, String, usize)> {
        let mut counts: HashMap<&Path, usize> = HashMap::new();
        for candidate in &self.candidates {
            *counts.entry(&candidate.project).or_default() += 1;
        }
        let mut projects: Vec<_> = counts
            .into_iter()
            .map(|(project, count)| {
                (
                    project.to_path_buf(),
                    self.facts.project_name(project).into_owned(),
                    count,
                )
            })
            .collect();
        projects.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        projects
    }

    /// The name a candidate's author goes by: its session's title while the
    /// daemon lists it.
    pub fn author_name(&self, candidate: &Candidate) -> Option<String> {
        author_name(candidate, &self.sessions)
    }

    /// The key the view answers while it has the keyboard and nothing in it
    /// took the key: `j` and `k` walk the list, Enter opens, `x` selects,
    /// Shift with `j` or `k` selects as it walks, Ctrl+A selects every row
    /// shown and Escape clears the selection. On a candidate's page, Escape
    /// goes back and `c` writes feedback.
    pub fn key(&self, event: &iced::keyboard::Event) -> Option<Action> {
        use iced::keyboard::{Event, Key, key::Named};
        let Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        if self.menu.is_some() {
            return None;
        }
        if self.page.is_none()
            && (modifiers.control() || modifiers.logo())
            && !modifiers.alt()
            && !modifiers.shift()
            && matches!(key.as_ref(), Key::Character(c) if c.eq_ignore_ascii_case("a"))
        {
            return (!self.row_ids.is_empty()).then_some(Action::SelectAll);
        }
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return None;
        }
        if let Some(page) = &self.page {
            return match key.as_ref() {
                // Escape closes the page's open menu first, its focus going
                // back to the control that opened it.
                Key::Named(Named::Escape) => match page.open_menu() {
                    Some(opener) => {
                        Some(Action::Page(page::Action::Dismiss(widget::Id::new(opener))))
                    }
                    None if !page.busy_with_input() => Some(Action::Back),
                    None => None,
                },
                Key::Character("c") => Some(Action::Page(page::Action::FocusComposer)),
                _ => None,
            };
        }
        let down = match key.as_ref() {
            Key::Character(c) if c.eq_ignore_ascii_case("j") => Some(true),
            Key::Character(c) if c.eq_ignore_ascii_case("k") => Some(false),
            Key::Named(Named::ArrowDown) => Some(true),
            Key::Named(Named::ArrowUp) => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let step = if down { 1 } else { -1 };
            return Some(if modifiers.shift() {
                Action::Extend(step)
            } else {
                Action::Step(step)
            });
        }
        match key.as_ref() {
            Key::Character(c) if c.eq_ignore_ascii_case("x") => Some(Action::ToggleCurrent),
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            Key::Named(Named::Escape) if !self.selection.is_empty() => Some(Action::ClearSelection),
            _ => None,
        }
    }

    pub fn view<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        if let Some(page) = &self.page {
            let context = page::Context {
                facts: &self.facts,
                modal_open,
                now_ms: self.now_ms.max(1),
                local: self.local,
                daemon_health,
            };
            return page.view(context).map(Action::Page);
        }
        let view = View {
            state: self,
            modal_open,
            shortcuts,
            daemon_health,
        };
        widget::column::with_children(vec![view.header(), design::horizontal_rule(), view.body()])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

/// What a [`pull_request_filter_picker`] raises.
pub struct PullRequestPicker<Message> {
    /// Opens or closes its menu.
    pub toggle: fn(bool) -> Message,
    pub choose: fn(PullRequestFilter) -> Message,
    /// Escape closed the menu: focus returns to this opener.
    pub dismiss: fn(widget::Id) -> Message,
}

/// The persistent with-or-without-a-pull-request filter, as a menu button
/// showing the current choice. Candidates and Worktrees share it, so each
/// says so under its choices with `note`, while the other view is offered.
pub fn pull_request_filter_picker<'a, Message: Clone + 'static>(
    id: &'static str,
    current: PullRequestFilter,
    open: bool,
    modal_open: bool,
    note: Option<&'static str>,
    messages: PullRequestPicker<Message>,
) -> Element<'a, Message> {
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
    .id(widget::Id::new(id))
    .class(crate::ui_controls::control_style(
        open || current != PullRequestFilter::Any,
        None,
    ))
    .padding([space::XS, space::S])
    .on_press_maybe((!modal_open).then(|| (messages.toggle)(!open)));
    let anchor = crate::interaction::tooltip(anchor, current.label());
    let choose = messages.choose;
    let content = (open && !modal_open).then(|| {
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
                            note.unwrap_or_default(),
                            current == filter,
                            choose(filter),
                        )
                        .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .width(MENU_WIDTH),
        )
    });
    popover(
        anchor,
        content,
        widget::popover::Position::Bottom,
        Close::new(
            (messages.toggle)(false),
            widget::Id::new(id),
            messages.dismiss,
        ),
    )
}

/// The control a candidate's row is, for the keyboard to move to: the same
/// node in every snapshot, so a screen reader hears focus move only when the
/// keyboard moves it. Candidates' IDs are unique, and so are their rows'.
pub fn row_id(id: CandidateId) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("candidates.row.{id}"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// What a query is matched against: the title, branch and description's
/// first line, one per line so no match spans two.
fn search_text(candidate: &Candidate) -> String {
    let branch = crate::work::branch_name(&candidate.branch);
    [
        candidate.title.as_str(),
        &branch.to_string_lossy(),
        candidate.description.lines().next().unwrap_or_default(),
    ]
    .join("\n")
    .to_lowercase()
}

/// Who works on the candidate now, most in need of the user first: its
/// author's sessions, and any session in its worktree.
pub fn activity(candidate: &Candidate, sessions: &[Session]) -> Option<Activity> {
    let mut working = None;
    for session in sessions.iter().filter(|session| {
        candidate
            .author
            .as_ref()
            .is_some_and(|author| author.lineage.0 == session.lineage)
            || (!candidate.worktree_gone
                && session.worktree.as_deref() == Some(candidate.worktree.as_path()))
    }) {
        if session.state.waits_on_user() {
            return Some(Activity::Waiting);
        }
        match session.state {
            ActivityState::Working => working = Some(Activity::Working),
            ActivityState::Background => {
                working.get_or_insert(Activity::Background);
            }
            _ => {}
        }
    }
    working
}

pub fn author_name(candidate: &Candidate, sessions: &[Session]) -> Option<String> {
    let author = candidate.author.as_ref()?;
    let session = sessions
        .iter()
        .find(|session| session.id == author.session)
        .or_else(|| {
            sessions
                .iter()
                .find(|session| session.lineage == author.lineage.0)
        });
    Some(
        session
            .and_then(|session| {
                session
                    .title
                    .clone()
                    .filter(|title| !title.trim().is_empty())
                    .or_else(|| session.provider.map(|provider| provider.label().to_owned()))
            })
            .unwrap_or_else(|| "An agent".to_owned()),
    )
}

/// A candidate's state, as a glyph in its tone and the word it reads as.
pub fn state_look(
    state: &CandidateState,
) -> (Icon, fn(&cosmic::Theme) -> iced::Color, &'static str) {
    match state {
        CandidateState::Open => (Icon::DraftPullRequest, design::success_color, "Open"),
        CandidateState::Queued { .. } => (Icon::CheckRunning, design::activity_color, "Queued"),
        CandidateState::Promoted { .. } => (
            Icon::PullRequest,
            design::accent_color,
            "Pull request opened",
        ),
        CandidateState::Discarded => (Icon::ClosedPullRequest, design::muted_color, "Dismissed"),
    }
}

pub(crate) fn state_glyph<'a, Message: 'a>(
    state: &CandidateState,
    size: u16,
) -> Element<'a, Message> {
    let (icon, color, label) = state_look(state);
    crate::interaction::tooltip(
        widget::icon(icon.handle())
            .size(size)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                widget::svg::Style {
                    color: Some(color(theme)),
                }
            }))),
        label,
    )
}

/// The branch a candidate is on, and the base it would merge into.
pub fn branches(candidate: &Candidate) -> String {
    format!(
        "{} → {}",
        crate::work::branch_name(&candidate.branch).to_string_lossy(),
        git::short_ref(&candidate.base_branch)
    )
}

#[derive(Clone, Copy)]
struct View<'a> {
    state: &'a State,
    modal_open: bool,
    shortcuts: &'a crate::settings::KeyboardShortcuts,
    daemon_health: &'a crate::daemon_health::State,
}

impl<'a> View<'a> {
    fn gated(&self, action: Action) -> Option<Action> {
        (!self.modal_open).then_some(action)
    }

    /// The title with the pane's controls, which wrap beneath it in a
    /// pane beside a chat rather than run past the pane's edge.
    fn toolbar(&self) -> Element<'a, Action> {
        let state = self.state;
        let filter = state.filter.view(
            FILTER,
            "Filter candidates",
            !self.modal_open,
            self.shortcuts,
            Action::Filter,
        );
        crate::ui_controls::pane_toolbar(
            design::title("Candidates").wrapping(iced::widget::text::Wrapping::None),
        )
        .push(self.project_picker())
        .push_flexible(filter, crate::ui_controls::search_toggle::MIN_WIDTH)
        .push(
            crate::work_ui::layout_switch(Layout::Candidates, true).map(|action| match action {
                crate::work_ui::Action::Layout(layout) => Action::Layout(layout),
                _ => Action::Layout(Layout::Candidates),
            }),
        )
        .spacing(space::S)
        .line_spacing(space::XS)
        .line_height(design::PRIMARY_CONTROL_SIZE)
        .into()
    }

    fn header(&self) -> Element<'a, Action> {
        let state = self.state;
        let toolbar = self.toolbar();
        let tabs = crate::ui_controls::view_tabs(
            [Tab::Open, Tab::Closed]
                .into_iter()
                .map(|tab| {
                    let count = state.counts[usize::from(tab == Tab::Closed)];
                    crate::ui_controls::ViewTab {
                        label: match tab {
                            Tab::Open => "Open".into(),
                            Tab::Closed => "Closed".into(),
                        },
                        description: match tab {
                            Tab::Open => "Candidates waiting for review, or for an agent".into(),
                            Tab::Closed => {
                                "Candidates that became pull requests, or were dismissed".into()
                            }
                        },
                        count: state.list.loaded().then(|| {
                            (
                                count.to_string().into(),
                                crate::ui_controls::CountTone::Neutral,
                            )
                        }),
                        selected: state.tab == tab,
                        id: None,
                        on_press: (state.tab != tab)
                            .then_some(Action::Tab(tab))
                            .and_then(|action| self.gated(action)),
                    }
                })
                .collect(),
            true,
        );
        // While anything is selected, what can be done to it takes the
        // filters' place, as a forge's list does. In a pane beside a chat,
        // the pickers move beneath the tabs rather than take their room.
        let options = if state.selection.is_empty() {
            // Tabs wrapped onto two lines keep the box beside their first.
            let inset =
                (design::PRIMARY_CONTROL_SIZE - crate::ui_controls::view_tab_height(true)) / 2.0;
            crate::ui_controls::pane_toolbar(
                widget::row::with_children(vec![
                    self.select_all_box(),
                    widget::container(tabs)
                        .padding(Padding {
                            top: inset,
                            ..Padding::ZERO
                        })
                        .into(),
                ])
                .spacing(space::S),
            )
            .push(self.pull_request_picker())
            .push(self.sort_picker())
        } else {
            self.selection_bar()
        }
        .spacing(space::S)
        .line_spacing(space::XS)
        .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header =
            widget::column::with_children(vec![toolbar, options.into()]).spacing(space::XS);
        // A list that never loaded says why in its body instead.
        if let Some(error) = state.list.stale() {
            header = header.push(crate::live_read::stale_notice(
                "the candidates",
                state.list.read_ms(),
                state.now_ms,
                error,
                crate::live_read::Retry::of(&state.list, self.gated(Action::Refresh)),
                self.daemon_health,
            ));
        }
        widget::container(header)
            .padding(Padding::from([space::S, space::L]))
            .width(Length::Fill)
            .into()
    }

    /// A menu button: the choice it shows, opening the choices.
    fn picker(
        &self,
        id: &'static str,
        label: String,
        name: &'static str,
        icon: Option<Icon>,
        content: impl FnOnce() -> Element<'a, Action>,
        toggle: fn(bool) -> Action,
        enabled: bool,
    ) -> Element<'a, Action> {
        let open = self.state.menu == Some(id);
        let mut parts: Vec<Element<'a, Action>> = Vec::new();
        if let Some(icon) = icon {
            parts.push(
                widget::icon(icon.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            );
        }
        parts.push(
            design::body(label)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
        parts.push(
            widget::icon(Icon::ChevronDown.handle())
                .size(design::COMPACT_ICON_SIZE)
                .into(),
        );
        let anchor = widget::button::custom(
            widget::row::with_children(parts)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        )
        .name(name)
        .id(widget::Id::new(id))
        .class(crate::ui_controls::control_style(open, None))
        .padding([space::XS, space::S])
        .on_press_maybe((enabled && !self.modal_open).then(|| toggle(!open)));
        let anchor = crate::interaction::tooltip(anchor, name);
        popover(
            anchor,
            (open && !self.modal_open).then(content),
            widget::popover::Position::Bottom,
            Close::new(toggle(false), widget::Id::new(id), Action::Dismiss),
        )
    }

    /// The box that selects every row shown, or clears the selection: mixed
    /// while only some are selected.
    fn select_all_box(&self) -> Element<'a, Action> {
        let state = self.state;
        let (selected, tip, chord, action) = if state.selection.covers(&state.row_ids) {
            (
                CheckState::Checked,
                "Clear selection".to_owned(),
                "Escape",
                Action::ClearSelection,
            )
        } else {
            (
                if state.selection.is_empty() {
                    CheckState::Unchecked
                } else {
                    CheckState::Mixed
                },
                format!("Select all {}", candidates(state.row_ids.len())),
                "Ctrl+A",
                Action::SelectAll,
            )
        };
        field::checkbox(selected)
            .name("Select all candidates")
            .on_press_maybe(
                (state.list.loaded() && !state.row_ids.is_empty())
                    .then_some(action)
                    .and_then(|action| self.gated(action)),
            )
            .tip(crate::interaction::TipBody::from(tip).shortcut(Some(chord)))
    }

    /// What can be done to the selection: what is selected at the start,
    /// the commands at the end, beneath it in a narrow pane.
    fn selection_bar(&self) -> crate::ui_controls::PaneToolbar<'a, Action> {
        let state = self.state;
        let count = state.selection.len();
        let mut selected = vec![
            self.select_all_box(),
            design::body(format!("{count} selected"))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        if !state.selection.covers(&state.row_ids) {
            selected.push(
                widget::button::custom(
                    design::caption(format!("Select all {}", state.row_ids.len()))
                        .class(cosmic::theme::Text::Custom(design::accent_text))
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .padding([space::XXS, space::XS])
                .class(cosmic::theme::Button::Text)
                .on_press_maybe(self.gated(Action::SelectAll))
                .into(),
            );
        }
        let mut toolbar = crate::ui_controls::pane_toolbar(
            widget::row::with_children(selected)
                .spacing(space::S)
                .align_y(Alignment::Center),
        );
        match state.bulk {
            Some(bulk) => {
                toolbar = toolbar.push(
                    widget::row::with_children(vec![
                        crate::ui_controls::activity_spinner(14.0, design::muted_color),
                        design::caption(match bulk {
                            Bulk::Steward(_) => "Queuing…",
                            Bulk::Dismiss { .. } => "Dismissing…",
                        })
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                )
            }
            None => {
                toolbar = toolbar.push(self.steward_picker());
                let dismissable = state.dismiss_targets().len();
                let dismiss = crate::ui_controls::button::secondary("Dismiss…")
                    .icon(Icon::ClosedPullRequest.handle())
                    .on_press_maybe(
                        (dismissable > 0)
                            .then_some(Action::DismissSelected)
                            .and_then(|action| self.gated(action)),
                    );
                toolbar = toolbar.push(if dismissable == 0 {
                    crate::interaction::tooltip(dismiss, "Only open candidates can be dismissed")
                } else {
                    dismiss.into()
                });
            }
        }
        toolbar.push(
            icon_button(Icon::Close, "Clear selection")
                .chord(Some("Escape"))
                .on_press_maybe(self.gated(Action::ClearSelection)),
        )
    }

    fn steward_picker(&self) -> Element<'a, Action> {
        let state = self.state;
        let eligible = state.steward_targets().len();
        let selected = state.selection.len();
        let rows = move || {
            let scope = if eligible == selected {
                String::new()
            } else {
                format!(" {eligible} of the {selected} selected are open and not queued.")
            };
            let soft = format!("Your steward automation keeps it moving, without merging.{scope}");
            let merge = format!("Your steward automation takes it through to merge.{scope}");
            pointer_moves_focus(
                widget::column::with_children(vec![
                    popover_item(
                        Icon::CheckRunning.handle(),
                        "Steward",
                        soft,
                        Action::Steward(StewardMode::Soft),
                    )
                    .into(),
                    popover_item(
                        Icon::MergedPullRequest.handle(),
                        "Steward to merge",
                        merge,
                        Action::Steward(StewardMode::Merge),
                    )
                    .into(),
                ])
                .width(MENU_WIDTH),
            )
        };
        let picker = self.picker(
            STEWARD_CONTROL_ID,
            "Steward".to_owned(),
            "Queue the selection for your steward automation",
            Some(Icon::CheckRunning),
            rows,
            Action::StewardMenu,
            eligible > 0,
        );
        if eligible == 0 {
            crate::interaction::tooltip(
                picker,
                "Only open candidates not yet queued can be stewarded",
            )
        } else {
            picker
        }
    }

    fn project_picker(&self) -> Element<'a, Action> {
        let state = self.state;
        let projects = state.projects();
        let name = state.project.as_ref().map_or_else(
            || "All projects".to_owned(),
            |project| state.facts.project_name(project).into_owned(),
        );
        let enabled = projects.len() > 1 || state.project.is_some();
        self.picker(
            PROJECT_CONTROL_ID,
            name,
            "Choose project",
            None,
            move || {
                let mut items = vec![owned(
                    None::<PathBuf>,
                    popover_choice(
                        Icon::Grid.handle(),
                        "All projects",
                        candidates(state.candidates.len()),
                        state.project.is_none(),
                        Action::Project(None),
                    ),
                )];
                items.extend(projects.into_iter().map(|(project, name, count)| {
                    let selected = state.project.as_ref() == Some(&project);
                    owned(
                        Some(project.clone()),
                        popover_choice(
                            Icon::Folder.handle(),
                            name,
                            candidates(count),
                            selected,
                            Action::Project(Some(project)),
                        ),
                    )
                }));
                widget::scrollable(pointer_moves_focus(
                    widget::column::with_children(items).width(MENU_WIDTH),
                ))
                .height(Length::Shrink)
                .into()
            },
            Action::ProjectMenu,
            enabled,
        )
    }

    fn pull_request_picker(&self) -> Element<'a, Action> {
        pull_request_filter_picker(
            PULL_REQUESTS_CONTROL_ID,
            self.state.pull_requests,
            self.state.menu == Some(PULL_REQUESTS_CONTROL_ID),
            self.modal_open,
            Some("The Worktrees view lists the same"),
            PullRequestPicker {
                toggle: Action::PullRequestMenu,
                choose: Action::PullRequests,
                dismiss: Action::Dismiss,
            },
        )
    }

    fn sort_picker(&self) -> Element<'a, Action> {
        let state = self.state;
        self.picker(
            SORT_CONTROL_ID,
            state.sort.label().to_owned(),
            "Sort candidates",
            None,
            move || {
                pointer_moves_focus(
                    widget::column::with_children(
                        Sort::ALL
                            .into_iter()
                            .map(|sort| {
                                popover_choice(
                                    Icon::Filter.handle(),
                                    sort.label(),
                                    match sort {
                                        Sort::Newest => "Filed most recently first",
                                        Sort::Oldest => "Filed longest ago first",
                                        Sort::Updated => "Changed most recently first",
                                    },
                                    state.sort == sort,
                                    Action::Sort(sort),
                                )
                                .into()
                            })
                            .collect::<Vec<_>>(),
                    )
                    .width(MENU_WIDTH),
                )
            },
            Action::SortMenu,
            true,
        )
    }

    fn body(&self) -> Element<'a, Action> {
        let state = self.state;
        if !state.list.loaded() {
            return match state.list.error() {
                Some(error) => crate::live_read::failed(
                    "Candidates couldn’t be read",
                    error,
                    crate::live_read::Retry::of(&state.list, self.gated(Action::Refresh)),
                    self.daemon_health,
                )
                .into(),
                None => widget::container(crate::ui_controls::activity_spinner(
                    20.0,
                    design::muted_color,
                ))
                .center(Length::Fill)
                .into(),
            };
        }
        if state.rows.is_empty() {
            return self.empty();
        }
        let rows = &state.rows;
        let keys = rows
            .iter()
            .map(|index| key(state.candidates[*index].id))
            .collect();
        let view = *self;
        // The rows are the options of a list box, which the keyboard moves
        // focus through; only those near view are built, so each says where
        // it is among them all.
        let mut list = widget::column::with_children(vec![crate::ui_controls::listbox::listbox(
            crate::ui_controls::culled_column(keys, move |index| {
                view.row(&state.candidates[rows[index]], index, rows.len())
            })
            .spacing(space::XS)
            .estimate(ROW_ESTIMATE)
            .keep_built(state.cursor.map(key)),
            crate::ui_controls::listbox::option_id("candidates.list"),
            "Candidates",
        )]);
        if state.truncated {
            list = list.push(
                design::caption(format!(
                    "Showing the newest {MAX_LISTED} candidates. Choose a project to see others."
                ))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill),
            );
        }
        // A row the keyboard moves to scrolls into view as it takes focus.
        crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
            crate::ui_controls::keep_in_place(
                widget::scrollable(widget::container(list.spacing(space::S)).padding(
                    design::with_vertical_rail(Padding::from([space::S, space::L])),
                ))
                .id(widget::Id::new(LIST_ID))
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
            ),
            design::base,
        ))
    }

    fn empty(&self) -> Element<'a, Action> {
        let state = self.state;
        let query = state.filter.query().trim();
        if !query.is_empty() {
            return placeholder("No candidates match")
                .icon(Icon::Search.handle())
                .detail(format!(
                    "No title, branch or description mentions “{query}”."
                ))
                .into();
        }
        if state.candidates.is_empty() {
            return placeholder("No candidates yet")
                .icon(Icon::DraftPullRequest.handle())
                .detail(
                    "When an agent files its work for review with `cagents candidates create`, \
                     it appears here to read, send feedback on, and open as a pull request.",
                )
                .into();
        }
        let other = match state.tab {
            Tab::Open => Tab::Closed,
            Tab::Closed => Tab::Open,
        };
        let mut placeholder = placeholder(match state.tab {
            Tab::Open => "No open candidates",
            Tab::Closed => "No closed candidates",
        })
        .icon(Icon::Inbox.handle());
        if state.pull_requests != PullRequestFilter::Any || state.project.is_some() {
            placeholder = placeholder
                .detail("None match the project and pull request filters.")
                .action(
                    crate::ui_controls::button::secondary("Show all")
                        .on_press_maybe(self.gated(Action::PullRequests(PullRequestFilter::Any))),
                );
        } else if state.counts[usize::from(other == Tab::Closed)] > 0 {
            placeholder = placeholder.action(
                crate::ui_controls::button::secondary(match other {
                    Tab::Open => "Show open",
                    Tab::Closed => "Show closed",
                })
                .on_press_maybe(self.gated(Action::Tab(other))),
            );
        }
        placeholder.into()
    }

    /// A row: its state, title and marks for what needs the user, then the
    /// project, branches, author and age, and how much it changes.
    fn row(&self, candidate: &'a Candidate, index: usize, count: usize) -> Element<'a, Action> {
        let state = self.state;
        let checked = state.selection.contains(candidate.id);
        let mut title = vec![
            state_glyph(&candidate.state, design::ROW_ICON_SIZE),
            crate::ui_controls::FadeText::heading(candidate.title.as_str())
                .width(Length::Fill)
                .into(),
        ];
        title.extend(self.marks(candidate));
        let calendar = crate::ui_controls::Calendar::at_unix_ms(state.now_ms);
        if let Some(updated) = Some(candidate.updated_ms)
            .filter(|at| *at != 0)
            .and_then(crate::ui_controls::timestamp_ms)
        {
            title.push(crate::interaction::tooltip(
                design::caption(calendar.compact(updated).text)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None),
                crate::interaction::RichTip::new(format!(
                    "Filed {}, updated {}",
                    crate::work_ui::ago(state.now_ms, candidate.created_ms),
                    calendar.recent(updated).in_sentence()
                ))
                .note(calendar.full(updated)),
            ));
        }
        let mut names = vec![
            state.facts.project_name(&candidate.project).into_owned(),
            branches(candidate),
        ];
        if let Some(author) = state.author_name(candidate) {
            names.push(format!("by {author}"));
        }
        let mut details: Vec<Element<'a, Action>> = vec![
            crate::ui_controls::FadeText::caption(names.join(" · "))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
        ];
        if let Some((_, stat)) = state.stats.get(&candidate.id) {
            details.push(crate::interaction::tooltip(
                crate::ui_controls::change_counts(&format!("+{} −{}", stat.added, stat.removed)),
                format!(
                    "{} changed against {}",
                    files(stat.files),
                    git::short_ref(&candidate.base_branch)
                ),
            ));
        }
        let lines = widget::column::with_children(vec![
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
            widget::container(
                widget::row::with_children(details)
                    .spacing(space::S)
                    .align_y(Alignment::Center),
            )
            .padding(Padding::ZERO.left(design::list::TEXT_INDENT))
            .into(),
        ])
        .spacing(space::XXS);
        let check = field::checkbox(checked)
            .name(format!("Select {}", candidate.title))
            .on_press_maybe(self.gated(Action::Check(candidate.id)))
            .tip(
                crate::interaction::TipBody::from(if checked { "Deselect" } else { "Select" })
                    .shortcut(Some("x")),
            );
        let current = state.cursor == Some(candidate.id);
        let button = widget::button::custom(
            widget::row::with_children(vec![check, lines.width(Length::Fill).into()])
                .spacing(space::XS)
                .align_y(Alignment::Center),
        )
        .name(row_name(candidate, state))
        .id(row_id(candidate.id))
        .class(row_style(current, checked))
        .padding([space::XS + space::XXS, space::S])
        .width(Length::Fill)
        .on_press_maybe(self.gated(Action::Click(candidate.id)));
        // Selected, to a screen reader, when it is the row the keyboard is
        // on; the checkbox says whether it is checked.
        crate::ui_controls::listbox::option_of(owned(candidate.id, button), current, index, count)
    }

    /// What may need the user about a candidate: an agent waiting or
    /// working, changes they have not seen, and what is gone.
    fn marks(&self, candidate: &'a Candidate) -> Vec<Element<'a, Action>> {
        let state = self.state;
        let mut marks = Vec::new();
        match state.activity.get(&candidate.id) {
            Some(Activity::Waiting) => marks.push(crate::interaction::tooltip(
                badge("Waiting for you", Tone::Themed(design::warning_color)),
                "An agent on this candidate waits for you",
            )),
            Some(Activity::Working) => marks.push(crate::interaction::tooltip(
                crate::ui_controls::activity_spinner(12.0, design::activity_color),
                "An agent is working on this candidate",
            )),
            Some(Activity::Background) => marks.push(crate::sidebar::attention_mark(
                crate::sidebar::AttentionState::Background,
                design::COMPACT_ICON_SIZE,
            )),
            None => {}
        }
        if Tab::Open.admits(&candidate.state) {
            match Seen::of(candidate) {
                Seen::New => marks.push(crate::interaction::tooltip(
                    badge("New", Tone::Themed(design::accent_color)),
                    "You haven’t opened this candidate yet",
                )),
                Seen::Updated => marks.push(crate::interaction::tooltip(
                    badge("Updated", Tone::Themed(design::accent_color)),
                    "Changed since you last opened it",
                )),
                Seen::Current => {}
            }
        }
        if let Some(unsent) = state.unsent.get(&candidate.id) {
            marks.push(crate::interaction::tooltip(
                badge("Draft", Tone::Themed(design::muted_color)),
                if unsent.has_drafts() {
                    "You have review comments you haven’t sent"
                } else {
                    "You have feedback you haven’t sent"
                },
            ));
        }
        if let Some(pull_request) = state.facts.pull_requests.get(&candidate.worktree) {
            marks.push(crate::interaction::tooltip(
                design::caption(format!("#{}", pull_request.number))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None),
                "Its worktree has this pull request",
            ));
        }
        if candidate.worktree_gone && Tab::Open.admits(&candidate.state) {
            marks.push(crate::interaction::tooltip(
                badge("Worktree deleted", Tone::Themed(design::muted_color)),
                "Its branch remains; its worktree was deleted",
            ));
        } else if state.unresolved.contains(&candidate.id) && Tab::Open.admits(&candidate.state) {
            marks.push(crate::interaction::tooltip(
                badge("Branch missing", Tone::Themed(design::warning_color)),
                "Its branch or base no longer exists",
            ));
        }
        marks
    }
}

/// What a screen reader announces for a row.
fn row_name(candidate: &Candidate, state: &State) -> String {
    let (_, _, look) = state_look(&candidate.state);
    let mut name = format!("Open {}, {}", candidate.title, look.to_lowercase());
    if state.selection.contains(candidate.id) {
        name.push_str(", selected");
    }
    match state.activity.get(&candidate.id) {
        Some(Activity::Waiting) => name.push_str(", an agent waits for you"),
        Some(Activity::Working) => name.push_str(", an agent is working"),
        Some(Activity::Background) => {
            name.push_str(", an agent is running something in the background");
        }
        None => {}
    }
    match Seen::of(candidate) {
        Seen::New => name.push_str(", new"),
        Seen::Updated => name.push_str(", updated since you last opened it"),
        Seen::Current => {}
    }
    name.push_str(&format!(", {}", branches(candidate)));
    name
}

/// A row's look: the keyboard's row outlined, as other cards are, and a
/// selected row tinted, so the two read apart.
fn row_style(current: bool, checked: bool) -> cosmic::theme::Button {
    if !checked {
        return crate::work_ui::card_style(current);
    }
    fn appearance(
        theme: &cosmic::Theme,
        focused: bool,
        lifted: bool,
        current: bool,
    ) -> widget::button::Style {
        let accent = design::accent_color(theme);
        let mut fill = design::mix(design::raised(theme), accent, 0.10);
        if lifted {
            let on: iced::Color = theme.current_container().on.into();
            fill = design::mix(fill, on, 0.04);
        }
        crate::ui_controls::focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: design::RADIUS_S.into(),
                border_width: design::BORDER_WIDTH,
                border_color: if current {
                    accent
                } else {
                    design::mix(design::hairline(theme), accent, 0.4)
                },
                text_color: Some(theme.current_container().on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    }
    fn class<const CURRENT: bool>() -> cosmic::theme::Button {
        cosmic::theme::Button::Custom {
            active: Box::new(|focused, theme| appearance(theme, focused, false, CURRENT)),
            disabled: Box::new(|theme| appearance(theme, false, false, CURRENT)),
            hovered: Box::new(|focused, theme| appearance(theme, focused, true, CURRENT)),
            pressed: Box::new(|focused, theme| appearance(theme, focused, true, CURRENT)),
        }
    }
    if current {
        class::<true>()
    } else {
        class::<false>()
    }
}

fn key(id: CandidateId) -> u64 {
    let (high, low) = id.as_u64_pair();
    high ^ low.rotate_left(17)
}

fn candidates(count: usize) -> String {
    match count {
        1 => "1 candidate".to_owned(),
        count => format!("{count} candidates"),
    }
}

pub(crate) fn files(count: u64) -> String {
    match count {
        1 => "1 file".to_owned(),
        count => format!("{count} files"),
    }
}

/// The candidates' rows the keyboard walks, as the application asks to
/// show them, for tests.
#[cfg(any(test, feature = "test-support"))]
impl State {
    pub fn cursor(&self) -> Option<CandidateId> {
        self.cursor
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn page_mut(&mut self) -> Option<&mut Page> {
        self.page.as_mut()
    }

    /// The ticket the list read in flight will answer with.
    pub fn reading_ticket(&self) -> Option<Ticket> {
        self.list.in_flight()
    }

    /// The ticket the open page's read in flight will answer with.
    pub fn page_reading_ticket(&self) -> Option<Ticket> {
        self.page.as_ref().and_then(Page::reading_ticket)
    }

    /// Makes the list `by` older than it is.
    pub fn age_list(&mut self, by: std::time::Duration) {
        self.list.age(by);
    }

    /// Makes the open page's read `by` older than it is.
    pub fn age_page(&mut self, by: std::time::Duration) {
        if let Some(page) = &mut self.page {
            page.age(by);
        }
    }
}

/// Shared for the Worktrees view: the candidate filed from each worktree,
/// the open one first.
pub fn by_worktree(candidates: &[Candidate]) -> HashMap<PathBuf, Arc<Candidate>> {
    let mut by_worktree: HashMap<PathBuf, Arc<Candidate>> = HashMap::new();
    for candidate in candidates {
        let replace = by_worktree.get(&candidate.worktree).is_none_or(|known| {
            (Tab::Open.admits(&candidate.state), candidate.created_ms)
                > (Tab::Open.admits(&known.state), known.created_ms)
        });
        if replace {
            by_worktree.insert(candidate.worktree.clone(), Arc::new(candidate.clone()));
        }
    }
    by_worktree
}
