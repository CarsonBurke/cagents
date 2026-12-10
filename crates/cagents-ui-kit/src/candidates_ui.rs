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

use crate::{
    agent::{ActivityState, Provider},
    candidates::{Candidate, CandidateId, State as CandidateState},
    design::{self, Tone, space},
    model::{ChannelId, TerminalId},
    settings::PullRequestFilter,
    sidebar::SidebarProject,
    ui_controls::{
        Close, Icon, badge, icon_button, owned, placeholder, popover, popover_item,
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
const MENU_WIDTH: f32 = 300.0;
/// A row's height before it has been measured: title, then what names it.
const ROW_ESTIMATE: f32 = 56.0;
/// The most candidates the list reads, a page at a time.
pub const MAX_LISTED: usize = 1_000;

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
}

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
    /// Reads the list again: the poll, or the user.
    Refresh,
    /// Reads the open page again, not the list.
    RefreshPage,
    Listed(u64, Result<Listed, String>),
    Stats(Vec<(CandidateId, git::Stat)>),
    /// The keyboard moves through the list, by this many rows.
    Step(isize),
    /// Opens the candidate under the keyboard.
    OpenCurrent,
    Open(CandidateId),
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
                | Self::Dismiss(_)
        ) || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.closes_menu())
    }

    /// Whether this is a reply from work the application carried out, which
    /// a dialog never blocks.
    pub fn is_reply(&self) -> bool {
        matches!(self, Self::Listed(..) | Self::Stats(_) | Self::Answer(..))
            || matches!(self, Self::Page(action) if action.is_reply())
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
    /// Read every candidate, a page at a time, and the live sessions, then
    /// answer [`Action::Listed`] with this ticket.
    List(u64),
    /// Count each candidate's changed lines, answering [`Action::Stats`].
    Stats(Vec<git::StatRequest>),
    /// What only a candidate's page asks for.
    Page(page::Effect),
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
    /// The ticket of the list read in flight, if any.
    reading: Option<u64>,
    ticket: u64,
    /// Whether a list has arrived since the view opened.
    loaded: bool,
    /// When the last list arrived, in Unix milliseconds.
    listed_ms: u64,
    truncated: bool,
    /// Why the last read failed, while the list shown is what was read
    /// before it.
    error: Option<String>,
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
    /// The row the keyboard is on.
    cursor: Option<CandidateId>,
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
    theme: crate::settings::EditorSyntaxTheme,
}

impl State {
    /// Forgets the view when the pane closes; the filters it was left with
    /// stay, as the board's do.
    pub fn reset(&mut self) {
        self.leave_page();
        let unsent = std::mem::take(&mut self.unsent);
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
            ticket: self.ticket,
            // Answers to the pages of before name visits that stay outdated.
            visit: self.visit,
            unsent,
            ..Self::default()
        };
    }

    /// The window's syntax theme, for the open page's diffs and code.
    pub fn set_theme(&mut self, theme: crate::settings::EditorSyntaxTheme) -> Vec<Effect> {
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

    /// What the view needs read when it is shown: the list, and the open
    /// page's candidate.
    pub fn shown_again(&mut self) -> Vec<Effect> {
        let mut effects: Vec<Effect> = self.read().into_iter().collect();
        if let Some(page) = &mut self.page {
            effects.extend(page.refresh().into_iter().map(Effect::Page));
        }
        effects
    }

    /// A list read, unless one is in flight.
    fn read(&mut self) -> Option<Effect> {
        if self.reading.is_some() {
            return None;
        }
        self.ticket = self.ticket.wrapping_add(1);
        self.reading = Some(self.ticket);
        Some(Effect::List(self.ticket))
    }

    /// A list read, when none is in flight and the list was last read more
    /// than `max_age` ago: for a view elsewhere in the window that links
    /// to candidates without showing this one.
    pub fn freshen(&mut self, max_age: std::time::Duration) -> Option<Effect> {
        let age = now_ms().saturating_sub(self.listed_ms);
        if u128::from(age) < max_age.as_millis() {
            return None;
        }
        self.read()
    }

    /// Whether a list read is in flight.
    pub fn reading(&self) -> bool {
        self.reading.is_some()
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
            Action::Refresh => self.shown_again(),
            Action::RefreshPage => self
                .page
                .as_mut()
                .map(Page::refresh)
                .unwrap_or_default()
                .into_iter()
                .map(Effect::Page)
                .collect(),
            Action::Listed(ticket, result) => {
                if self.reading != Some(ticket) {
                    return Vec::new();
                }
                self.reading = None;
                match result {
                    Ok(listed) => {
                        self.loaded = true;
                        self.listed_ms = self.now_ms;
                        self.error = None;
                        self.truncated = listed.truncated;
                        self.take(listed.candidates, listed.sessions);
                        self.count()
                    }
                    Err(error) => {
                        self.error = Some(error);
                        Vec::new()
                    }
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
                // to delete.
                match action {
                    page::Action::Discarded(true, Ok(candidate)) if !candidate.worktree_gone => {
                        vec![Effect::Page(page::Effect::DeleteWorktree(
                            candidate.worktree,
                        ))]
                    }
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
        self.rows = rows;
        self.counts = counts;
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
    /// took the key: `j` and `k` walk the list, Enter opens, Escape goes
    /// back, and `c` writes feedback on a candidate's page.
    pub fn key(&self, event: &iced::keyboard::Event) -> Option<Action> {
        use iced::keyboard::{Event, Key, key::Named};
        let Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return None;
        }
        if self.menu.is_some() {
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
        match key.as_ref() {
            Key::Character("j") | Key::Named(Named::ArrowDown) => Some(Action::Step(1)),
            Key::Character("k") | Key::Named(Named::ArrowUp) => Some(Action::Step(-1)),
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            _ => None,
        }
    }

    pub fn view<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        if let Some(page) = &self.page {
            let context = page::Context {
                facts: &self.facts,
                modal_open,
                now_ms: self.now_ms.max(1),
                local: self.local,
            };
            return page.view(context).map(Action::Page);
        }
        let view = View {
            state: self,
            modal_open,
            shortcuts,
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
/// says so under its choices with `note`.
pub fn pull_request_filter_picker<'a, Message: Clone + 'static>(
    id: &'static str,
    current: PullRequestFilter,
    open: bool,
    modal_open: bool,
    note: &'static str,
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
        widget::column::with_children(
            PullRequestFilter::ALL
                .into_iter()
                .map(|filter| {
                    popover_item(
                        match filter {
                            PullRequestFilter::Any => Icon::Grid,
                            PullRequestFilter::With => Icon::PullRequest,
                            PullRequestFilter::Without => Icon::DraftPullRequest,
                        }
                        .handle(),
                        filter.label(),
                        note,
                        choose(filter),
                    )
                    .selected(current == filter)
                    .into()
                })
                .collect::<Vec<_>>(),
        )
        .width(MENU_WIDTH)
        .into()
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
    let mut working = false;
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
        working |= session.state == ActivityState::Working;
    }
    working.then_some(Activity::Working)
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
}

impl<'a> View<'a> {
    fn gated(&self, action: Action) -> Option<Action> {
        (!self.modal_open).then_some(action)
    }

    fn header(&self) -> Element<'a, Action> {
        let state = self.state;
        let filter = state.filter.view(
            FILTER,
            "Filter candidates",
            !self.modal_open,
            self.shortcuts,
            Action::Filter,
        );
        let refresh: Element<'a, Action> = if state.reading() {
            crate::interaction::tooltip(
                widget::container(crate::ui_controls::activity_spinner(
                    14.0,
                    design::muted_color,
                ))
                .center(Length::Fixed(design::PRIMARY_CONTROL_SIZE)),
                "Reading candidates…",
            )
        } else {
            icon_button(Icon::Refresh, "Read candidates again")
                .on_press_maybe(self.gated(Action::Refresh))
                .into()
        };
        let toolbar = widget::row::with_children(vec![
            design::title("Candidates")
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            self.project_picker(),
            filter,
            crate::work_ui::layout_switch(Layout::Candidates).map(|action| match action {
                crate::work_ui::Action::Layout(layout) => Action::Layout(layout),
                _ => Action::Layout(Layout::Candidates),
            }),
            refresh,
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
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
                        count: state.loaded.then(|| {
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
        let options = widget::row::with_children(vec![
            widget::container(tabs).width(Length::Fill).into(),
            self.pull_request_picker(),
            self.sort_picker(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        let mut header =
            widget::column::with_children(vec![toolbar.into(), options.into()]).spacing(space::XS);
        if let Some(error) = &state.error {
            header = header.push(
                design::caption(if state.loaded {
                    format!("Showing the candidates read earlier: {error}")
                } else {
                    error.clone()
                })
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .width(Length::Fill),
            );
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
                    popover_item(
                        Icon::Grid.handle(),
                        "All projects",
                        candidates(state.candidates.len()),
                        Action::Project(None),
                    )
                    .selected(state.project.is_none()),
                )];
                items.extend(projects.into_iter().map(|(project, name, count)| {
                    let selected = state.project.as_ref() == Some(&project);
                    owned(
                        Some(project.clone()),
                        popover_item(
                            Icon::Folder.handle(),
                            name,
                            candidates(count),
                            Action::Project(Some(project)),
                        )
                        .selected(selected),
                    )
                }));
                widget::scrollable(widget::column::with_children(items).width(MENU_WIDTH))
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
            "The Worktrees view lists the same",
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
                widget::column::with_children(
                    Sort::ALL
                        .into_iter()
                        .map(|sort| {
                            popover_item(
                                Icon::Filter.handle(),
                                sort.label(),
                                match sort {
                                    Sort::Newest => "Filed most recently first",
                                    Sort::Oldest => "Filed longest ago first",
                                    Sort::Updated => "Changed most recently first",
                                },
                                Action::Sort(sort),
                            )
                            .selected(state.sort == sort)
                            .into()
                        })
                        .collect::<Vec<_>>(),
                )
                .width(MENU_WIDTH)
                .into()
            },
            Action::SortMenu,
            true,
        )
    }

    fn body(&self) -> Element<'a, Action> {
        let state = self.state;
        if !state.loaded {
            return match &state.error {
                Some(_) => placeholder("Candidates couldn’t be read")
                    .icon(Icon::Warning.handle())
                    .detail("The reason is above. Cagents reads them again shortly.")
                    .action(
                        crate::ui_controls::button::secondary("Try again")
                            .on_press_maybe(self.gated(Action::Refresh)),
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
        let selected = state.cursor == Some(candidate.id);
        let button = widget::button::custom(lines)
            .name(row_name(candidate, state))
            .id(row_id(candidate.id))
            .class(crate::work_ui::card_style(selected))
            .padding([space::XS + space::XXS, space::S])
            .width(Length::Fill)
            .on_press_maybe(self.gated(Action::Open(candidate.id)));
        // Selected when it is the row the keyboard is on.
        crate::ui_controls::listbox::option_of(owned(candidate.id, button), selected, index, count)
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
    match state.activity.get(&candidate.id) {
        Some(Activity::Waiting) => name.push_str(", an agent waits for you"),
        Some(Activity::Working) => name.push_str(", an agent is working"),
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
