//! The Candidates view of the Work pane: every branch in progress and every
//! open pull request, as one list across projects to go through, pick from
//! and act on. What an agent filed for review is the same work under a title
//! and description of its own, and has a page, where the user reads what
//! changed, tells the agent what to do next, and opens the pull request or
//! dismisses it.
//!
//! The daemon owns all of it. The branches and pull requests are the Work
//! board's ([`crate::work_ui`]), which the daemon pushes; what was filed is
//! read on a schedule. Every read and every Git command runs where the
//! application sends it, off the update thread, and comes back as an
//! [`Action`]: the view never blocks to learn anything.

pub mod git;
mod list;
pub mod page;
mod rows;
pub mod selection;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{Element, iced, widget};

pub use page::{COMPOSER_ID, Destination, Draft, Outgoing, Page, PageTab, TIMELINE_PAGE};
pub use selection::Selection;

use rows::{Counts, Figures, Filter, Fold, GroupKey, Line, Listing, Row, Standing};

use crate::{
    agent::{ActivityState, Provider},
    candidates::{Candidate, CandidateId, Revision, State as CandidateState},
    design,
    live_read::{LiveRead, Ticket},
    model::{ChannelId, TerminalId},
    settings::{
        CandidateGroup, CandidateProperty, CandidateSort, CandidatesDisplay, PullRequestFilter,
    },
    sidebar::SidebarProject,
    ui_controls::{Icon, listbox::option_id},
    work::{Board, ConversationPullRequests, TranscriptCoverage},
    work_ui::{self, CardRef},
};

/// The field that filters the list.
pub const FILTER_ID: &str = "candidates.filter";
/// The scrolled list of candidates, which the keyboard walks.
pub const LIST_ID: &str = "candidates.list";
const PROJECT_CONTROL_ID: &str = "candidates.project";
const DISPLAY_CONTROL_ID: &str = "candidates.display";
/// The most filed candidates the list reads, a page at a time.
pub const MAX_LISTED: usize = 1_000;
/// How often what was filed is checked while it, or a view linking to it, is
/// on screen. A check is one small revision request; the candidates
/// themselves are read only when the revision moved. It matches how often
/// the daemon looks at the candidates' branches and sessions while someone
/// asks.
pub const LIST_POLL: Duration = Duration::from_secs(10);
/// How long the rows hold their places after the person last did something
/// here. Work that changes meanwhile changes where it stands; only when they
/// have been away a while is it sorted again.
const SETTLED: Duration = Duration::from_secs(10 * 60);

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
    /// The picture of each project that has one, by its key.
    pub avatars: HashMap<PathBuf, iced::advanced::image::Handle>,
}

impl Facts {
    /// Reads the facts from the window's projects.
    pub fn of(projects: &[SidebarProject]) -> Self {
        let mut facts = Self::default();
        for project in projects {
            facts
                .projects
                .insert(project.repository.clone(), project.name.clone());
            if let Some(avatar) = &project.avatar {
                facts
                    .avatars
                    .insert(project.repository.clone(), avatar.clone());
            }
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
    candidates: Vec<Candidate>,
    /// What each says first, by position among the candidates.
    summaries: Vec<Option<String>>,
    sessions: Vec<Session>,
    /// The daemon's revision of the candidates, read before the pages, or
    /// `None` from a daemon that keeps none.
    revision: Option<Revision>,
}

impl Listed {
    /// Takes what was read, and reads each description's first sentence
    /// here, where the list was read rather than where it is drawn.
    pub fn new(
        candidates: Vec<Candidate>,
        sessions: Vec<Session>,
        revision: Option<Revision>,
    ) -> Self {
        Self {
            summaries: candidates.iter().map(summary).collect(),
            candidates,
            sessions,
            revision,
        }
    }
}

/// What a filed candidate's description says first.
fn summary(candidate: &Candidate) -> Option<String> {
    crate::work::first_sentence(&candidate.description)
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

/// The work to show when the list is opened from elsewhere in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Only {
    /// One project's, by its repository.
    Project(PathBuf),
    /// What one conversation did, wherever that is.
    Conversation(TerminalId),
}

/// The conversation whose work is shown, which the filter field names.
#[derive(Debug)]
struct Chat {
    id: TerminalId,
    name: String,
    provider: Option<Provider>,
    /// What it did, once the daemon has said.
    work: Option<Arc<ConversationPullRequests>>,
}

/// Each candidate that was to be dismissed, and how that came out.
pub type Dismissals = Vec<(CandidateId, Result<Box<Candidate>, String>)>;

#[derive(Debug, Clone)]
pub enum Action {
    /// What is typed in the filter field.
    Query(String),
    /// Moves the keyboard to the filter field, as Find in pane does.
    Find,
    /// The filter field's clear button, and Escape in it: empties it, or
    /// once it is empty gives the keyboard back to the list.
    ClearFilter,
    ProjectMenu(bool),
    Project(Option<PathBuf>),
    PullRequests(PullRequestFilter),
    /// Shows only the work an agent is on, or all of it again.
    WorkedOn(bool),
    DisplayMenu(bool),
    /// Says this of each piece of work, or no longer.
    Show(CandidateProperty, bool),
    /// Sorts the list by this, or the other way around when it already is.
    Sort(CandidateSort),
    Group(CandidateGroup),
    /// Lets go of every choice that narrows the list, but not of what is
    /// typed.
    ShowAll,
    /// Shows everyone's work again beside the conversation's that is shown.
    /// `typing` is whether that came from the filter field, which then keeps
    /// the keyboard.
    ShowRest {
        typing: bool,
    },
    /// Moves to the conversation whose work is shown.
    OpenChat,
    /// Lists the rows of a kind, or folds them away.
    Fold(Fold, bool),
    /// Escape closed an open menu: focus goes back to what opened it.
    Dismiss(widget::Id),
    /// Reads what was filed and the open page again now: Try again, or a
    /// change made here that they should show.
    Refresh,
    /// Reads what was filed and the open page when each is due: their
    /// schedule.
    Tick,
    /// The answer to a read of what was filed: `None` when the revision it
    /// checked first was the one last read.
    Listed(Ticket, Result<Option<Listed>, String>),
    /// The keyboard moves through the list, by this many lines.
    Step(isize),
    /// The keyboard moves by this many lines, selecting what it passes.
    Extend(isize),
    /// Opens the work under the keyboard, or what its line folds away.
    OpenCurrent,
    /// Selects the row under the keyboard, or takes it out.
    ToggleCurrent,
    /// A row was clicked: it opens, or with Ctrl or Shift held, selects.
    Click(CardRef),
    /// A row's own mark was pressed: adds the row to the selection or takes
    /// it out, and does the same to the rows a drag from there passes.
    Check(CardRef),
    /// That drag now goes from the row it began on to this one.
    CheckTo(CardRef),
    /// The button that pressed the mark was let go.
    CheckEnd,
    /// A group's own mark: the same for every row listed under it.
    CheckGroup(GroupKey),
    /// Selects every row listed.
    SelectAll,
    ClearSelection,
    /// Asks to dismiss what is selected and still open.
    DismissSelected,
    /// The person confirmed dismissing these candidates.
    DismissConfirmed {
        ids: Vec<CandidateId>,
        delete_worktrees: bool,
    },
    /// The daemon's answers to dismissing them.
    Dismissed {
        delete_worktrees: bool,
        results: Dismissals,
    },
    /// Back to the list from a candidate's page.
    Back,
    /// What only a candidate's page does.
    Page(page::Action),
    /// The application's answer to an effect of the page opened as this
    /// visit. A page closed or replaced since never sees it, so a slow read
    /// cannot land on another page.
    Answer(u64, page::Action),
    /// What the parts this view takes from the Work board do: switching to
    /// another of the pane's views, and what the board says of itself.
    Work(Box<work_ui::Action>),
}

impl Action {
    /// Whether this only closes an open menu, which nothing ever needs to
    /// refuse.
    pub fn closes_menu(&self) -> bool {
        matches!(
            self,
            Self::ProjectMenu(false) | Self::DisplayMenu(false) | Self::Dismiss(_)
        ) || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.closes_menu())
    }

    /// Whether this is a reply from work the application carried out, which
    /// a dialog never blocks.
    pub fn is_reply(&self) -> bool {
        matches!(
            self,
            Self::Listed(..) | Self::Answer(..) | Self::Dismissed { .. }
        ) || matches!(self, Self::Page(action) if action.is_reply())
    }

    /// Whether this answers a change the person asked for, such as a
    /// dismissal, rather than a read. What it still owes them, such as
    /// deleting a dismissed candidate's worktree or saying a dismissal
    /// failed, follows even once the view that asked is gone.
    pub fn answers_change(&self) -> bool {
        matches!(self, Self::Dismissed { .. })
            || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.answers_change())
    }
}

/// What only the application can do for this view.
#[derive(Debug, Clone)]
pub enum Effect {
    Focus(widget::Id),
    /// Leave the keyboard on this line of the list, which a press acted on,
    /// as [`crate::interaction::leave_keyboard_on`] does.
    LeaveKeyboardOn(widget::Id),
    /// Hand the keyboard back to this control, which opened a popover just
    /// dismissed, as [`crate::ui_controls::return_focus`] does.
    ReturnFocus(widget::Id),
    /// Focus this line of the list and scroll the list to show it.
    Reveal(widget::Id),
    /// Focus this line of the list and scroll until what follows it shows.
    RevealAfter(widget::Id),
    /// Open this work.
    Show(CardRef),
    /// Open this pull request, which the board has no card for.
    OpenPullRequest {
        project: PathBuf,
        number: u64,
        url: String,
    },
    /// Move to this conversation.
    OpenChat(TerminalId),
    /// Hand the Work board what one of its parts here was asked to do.
    Work(Box<work_ui::Action>),
    /// Remember the pull request filter, which the Worktrees view shares.
    SavePullRequestFilter(PullRequestFilter),
    /// Remember what the list shows and its order.
    SaveDisplay(CandidatesDisplay),
    /// Read the daemon's revision of the candidates and, unless it is the
    /// one given, every candidate, a page at a time, and the live sessions,
    /// then answer [`Action::Listed`] with this ticket.
    List(Ticket, Option<Revision>),
    /// What only a candidate's page asks for.
    Page(page::Effect),
    /// Ask the person to confirm dismissing these, with what goes with them,
    /// answering [`Action::DismissConfirmed`].
    ConfirmDismiss(Vec<Candidate>),
    /// Dismiss each candidate, answering [`Action::Dismissed`].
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

/// The line of the list the keyboard is on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cursor {
    Card(CardRef),
    /// The line that folds these rows away.
    Fold(Fold),
}

#[derive(Debug, Default)]
pub struct State {
    /// The branches and pull requests there are, as the Work board has them.
    board: Option<Arc<Board>>,
    /// What was filed for review, and what each of those says first.
    candidates: Vec<Candidate>,
    summaries: Vec<Option<String>>,
    /// The read of what was filed: in flight, when it last succeeded, and
    /// why it last failed while the list shows what was read before.
    list: ListRead,
    sessions: Vec<Session>,
    facts: Facts,
    /// The facts' projects revision, so they are read again only when the
    /// projects change.
    facts_revision: Option<u64>,
    /// All the work there is to go through, listed or not.
    rows: Vec<Row>,
    filter: Filter,
    display: CandidatesDisplay,
    /// The conversation whose work alone is shown, if any.
    chat: Option<Chat>,
    /// The rows the filter lets through, in order.
    listing: Listing,
    /// What is drawn from top to bottom, and each line's identity among the
    /// list's widgets.
    lines: Vec<Line>,
    keys: Vec<u64>,
    /// The cards on those lines that can be selected, in order, for ranges
    /// and select all.
    shown: Vec<CardRef>,
    counts: Counts,
    figures: Figures,
    several_projects: bool,
    /// Whether the merged and the old rows are listed, once the person
    /// chose. Until then they are only where the filter leaves nothing else.
    merged_unfolded: Option<bool>,
    old_unfolded: Option<bool>,
    /// When the person last did something here, which holds the rows still.
    touched: Option<Instant>,
    /// Whether they scrolled the list since this was last looked at, and
    /// how far down it is, which the list notes as it moves.
    scrolled: Cell<bool>,
    scroll_y: Cell<f32>,
    /// The open menu: its opener's identity.
    menu: Option<&'static str>,
    cursor: Option<Cursor>,
    /// The work picked to act on together.
    selection: Selection,
    /// Whether the daemon is dismissing what was selected; more waits.
    dismissing: bool,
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
    /// Forgets the view when the pane closes. The project and the kind of
    /// work it was left with stay, as the board's do; what was typed was for
    /// finding something then.
    pub fn reset(&mut self) {
        self.leave_page();
        let unsent = std::mem::take(&mut self.unsent);
        // Answers to a read from before stay outdated.
        let mut list = std::mem::take(&mut self.list);
        list.forget();
        *self = Self {
            filter: Filter {
                project: self.filter.project.take(),
                pull_requests: self.filter.pull_requests,
                ..Filter::default()
            },
            display: std::mem::take(&mut self.display),
            local: self.local,
            theme: self.theme,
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

    pub fn page(&self) -> Option<&Page> {
        self.page.as_ref()
    }

    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// The candidate a channel or session is about, among those filed.
    pub fn by_worktree(&self, worktree: &Path) -> Option<&Candidate> {
        self.candidates
            .iter()
            .filter(|candidate| candidate.worktree == worktree)
            .max_by_key(|candidate| (rows::is_open(&candidate.state), candidate.created_ms))
    }

    /// What was filed from this work and still waits for a decision.
    pub fn filed_from(&self, card: &CardRef) -> Option<&Candidate> {
        self.rows
            .iter()
            .find(|row| row.card == *card)
            .and_then(|row| self.candidates.get(row.filed?))
            .filter(|candidate| rows::is_open(&candidate.state))
    }

    pub fn set_pull_request_filter(&mut self, filter: PullRequestFilter) {
        if self.filter.pull_requests != filter {
            self.filter.pull_requests = filter;
            self.relist();
        }
    }

    /// Takes what the list shows and its order, sorting it again only when
    /// that changed.
    pub fn set_display(&mut self, display: &CandidatesDisplay) {
        if self.display == *display {
            return;
        }
        let ordered = self.display.orders_as(display);
        self.display.clone_from(display);
        if !ordered {
            self.arrange(None);
        }
    }

    /// Whether Git reads run on this computer, where the candidates are.
    pub fn set_local(&mut self, local: bool) {
        self.local = local;
    }

    /// Takes the window's facts about projects again when they changed.
    pub fn refresh(&mut self, revision: u64, projects: &[SidebarProject]) {
        if self.facts_revision != Some(revision) {
            self.facts_revision = Some(revision);
            self.facts = Facts::of(projects);
        }
    }

    pub fn facts(&self) -> &Facts {
        &self.facts
    }

    /// Takes the branches and pull requests there are now.
    pub fn show_board(&mut self, board: Option<&Arc<Board>>) {
        if self.board.as_ref().map(Arc::as_ptr) == board.map(Arc::as_ptr) {
            return;
        }
        self.note_scroll();
        let held = self.holds(Instant::now());
        self.board = board.cloned();
        self.reread(held);
    }

    /// What the view needs read when it is shown: what was filed, and when
    /// `include_page` is true, the open page's candidate. Someone who comes
    /// back to it finds the latest work first, unless they left a selection
    /// among the rows.
    pub fn shown_again(&mut self, include_page: bool) -> Vec<Effect> {
        self.now_ms = now_ms();
        self.touched = Some(Instant::now());
        if self.selection.is_empty() {
            self.arrange(None);
        }
        self.read_again(include_page)
    }

    fn read_again(&mut self, include_page: bool) -> Vec<Effect> {
        let mut effects: Vec<Effect> = self.read().into_iter().collect();
        if include_page && let Some(page) = &mut self.page {
            effects.extend(page.refresh().into_iter().map(Effect::Page));
        }
        effects
    }

    /// A read of what was filed, unless one is in flight.
    fn read(&mut self) -> Option<Effect> {
        let ticket = self.list.start()?;
        Some(Effect::List(
            ticket,
            self.list.revision(Instant::now()).copied(),
        ))
    }

    /// A read of what was filed, when none is in flight and one is due: its
    /// schedule, a view coming back into view, or a view elsewhere in the
    /// window that links to candidates without showing this one.
    pub fn freshen(&mut self) -> Option<Effect> {
        if self.list.due(Instant::now()) {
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

    /// Owes what was filed and the open page a read regardless of age: the
    /// daemon answers again after an outage, or the computer woke, and
    /// either may have changed meanwhile.
    pub fn owe(&mut self) {
        let now = Instant::now();
        self.list.owe(now);
        if let Some(page) = &mut self.page {
            page.owe(now);
        }
    }

    /// Whether what was filed owes a read regardless of age.
    pub fn list_owed(&self) -> bool {
        self.list.owed()
    }

    /// Whether the open page owes a read regardless of age.
    pub fn page_owed(&self) -> bool {
        self.page.as_ref().is_some_and(Page::owed)
    }

    /// When the next read of what was filed falls due, while none is in
    /// flight.
    pub fn list_due_at(&self) -> Option<Instant> {
        self.list.next()
    }

    /// When the open page's next read falls due, while none is in flight.
    pub fn page_due_at(&self) -> Option<Instant> {
        self.page.as_ref().and_then(Page::due_at)
    }

    /// Whether a read of what was filed is in flight.
    pub fn reading(&self) -> bool {
        self.list.reading()
    }

    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        self.now_ms = now_ms();
        self.note_scroll();
        if !action.is_reply() && !matches!(action, Action::Refresh | Action::Tick) {
            self.touched = Some(Instant::now());
            // Anything else the person does settles the rows being swept.
            if !matches!(
                action,
                Action::Extend(_) | Action::CheckTo(_) | Action::CheckEnd
            ) {
                self.selection.end_sweep();
            }
        }
        match action {
            Action::Query(query) => {
                self.menu = None;
                // The keyboard goes on from the first row that matches, and
                // from the one it was on once all of them are listed again.
                if !query.trim().is_empty() {
                    self.cursor = None;
                }
                self.filter.query = query;
                self.relist();
                Vec::new()
            }
            Action::Find => {
                self.menu = None;
                vec![Effect::Focus(widget::Id::new(FILTER_ID))]
            }
            Action::ClearFilter if self.filter.query.is_empty() => self.resume(),
            Action::ClearFilter => {
                let mut effects = self.update(Action::Query(String::new()));
                effects.push(Effect::Focus(widget::Id::new(FILTER_ID)));
                effects
            }
            Action::ProjectMenu(open) => self.toggle(PROJECT_CONTROL_ID, open),
            Action::Project(project) => {
                self.menu = None;
                self.filter.project = project;
                self.relist();
                Vec::new()
            }
            Action::PullRequests(filter) => {
                self.set_pull_request_filter(filter);
                vec![Effect::SavePullRequestFilter(filter)]
            }
            Action::WorkedOn(only) => {
                self.filter.worked_on = only;
                self.relist();
                Vec::new()
            }
            Action::DisplayMenu(open) => self.toggle(DISPLAY_CONTROL_ID, open),
            Action::Show(property, shown) => self.arranged(|display| display.show(property, shown)),
            Action::Sort(sort) => self.arranged(|display| {
                display.reversed = display.sort == sort && !display.reversed;
                display.sort = sort;
            }),
            Action::Group(group) => self.arranged(|display| display.group = group),
            Action::ShowAll => {
                let saved = self.widen(self.filter.typed());
                self.chat = None;
                self.reread(false);
                // The button that had the keyboard went with the choices.
                let mut effects = self.resume();
                effects.extend(saved);
                effects
            }
            Action::ShowRest { typing } => {
                if self.chat.take().is_none() {
                    return Vec::new();
                }
                self.show_afresh();
                if typing {
                    vec![Effect::Focus(widget::Id::new(FILTER_ID))]
                } else {
                    // The row the keyboard is on may now be far down the
                    // list.
                    self.resume()
                }
            }
            Action::OpenChat => self
                .chat
                .iter()
                .map(|chat| Effect::OpenChat(chat.id))
                .collect(),
            Action::Fold(fold, open) => {
                *self.unfolded(fold) = Some(open);
                self.set_lines();
                self.cursor = Some(Cursor::Fold(fold));
                vec![if open {
                    Effect::RevealAfter(fold_id(fold))
                } else {
                    Effect::Reveal(fold_id(fold))
                }]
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
            Action::Refresh => {
                // A read in flight may predate what this is to show.
                self.list.owe(Instant::now());
                self.read_again(true)
            }
            Action::Tick => {
                let mut effects: Vec<Effect> = self.freshen().into_iter().collect();
                effects.extend(self.freshen_page());
                effects
            }
            Action::Listed(ticket, result) => {
                let now = Instant::now();
                // What was filed joins a list that waited for it in order,
                // and one already shown without moving its rows.
                let held = self.holds(now);
                // Unchanged since it was read, or failed, it leaves the list
                // as it is; the view says when it failed.
                if let Some(Some(listed)) = self.list.finish(ticket, now, result) {
                    self.list.set_revision(listed.revision, now);
                    self.candidates = listed.candidates;
                    self.summaries = listed.summaries;
                    self.sessions = listed.sessions;
                    if let Some(page) = &mut self.page {
                        page.set_sessions(self.sessions.clone());
                    }
                    self.reread(held);
                }
                Vec::new()
            }
            Action::Step(step) => self.step(step),
            Action::Extend(step) => self.extend(step),
            Action::OpenCurrent => match self.current() {
                Some((_, Line::Row(row))) => self.open(self.rows[row].card.clone()),
                Some((_, Line::Fold(fold))) => self.update(Action::Fold(fold, !self.unfolds(fold))),
                Some((_, Line::Group(_))) | None => Vec::new(),
            },
            Action::ToggleCurrent => match self.current() {
                Some((line, Line::Row(row))) => {
                    if self.rows[row].selectable() {
                        self.selection.toggle(&self.rows[row].card);
                    }
                    self.go_to(line)
                }
                Some((_, Line::Fold(fold))) => self.update(Action::Fold(fold, !self.unfolds(fold))),
                Some((_, Line::Group(_))) | None => Vec::new(),
            },
            Action::Click(card) => {
                if self.modifiers.shift() || self.modifiers.control() || self.modifiers.logo() {
                    self.check(card)
                } else {
                    let show = self.open(card);
                    self.left_on().into_iter().chain(show).collect()
                }
            }
            Action::Check(card) => {
                // With Shift held the press selects a range, which a drag
                // would only take apart again.
                let sweeps = !self.modifiers.shift();
                if sweeps {
                    self.selection.begin_sweep(&card);
                }
                self.check(card)
            }
            Action::CheckTo(card) => {
                if self.selection.sweep_to(&card, &self.shown) {
                    self.cursor = Some(Cursor::Card(card));
                }
                Vec::new()
            }
            Action::CheckEnd => {
                self.selection.end_sweep();
                self.left_on().into_iter().collect()
            }
            Action::CheckGroup(key) => {
                let listed = self
                    .listing
                    .groups
                    .iter()
                    .filter(|group| group.key == key)
                    .flat_map(|group| &group.rows)
                    .map(|row| &self.rows[*row])
                    .filter(|row| row.selectable());
                self.selection.toggle_all(listed.map(|row| &row.card));
                Vec::new()
            }
            Action::SelectAll => {
                self.selection.all(&self.shown);
                Vec::new()
            }
            Action::ClearSelection => {
                self.selection.clear();
                Vec::new()
            }
            Action::DismissSelected => {
                self.menu = None;
                let targets: Vec<_> = self.targets(rows::is_open).into_iter().cloned().collect();
                if self.dismissing || targets.is_empty() {
                    return Vec::new();
                }
                vec![Effect::ConfirmDismiss(targets)]
            }
            Action::DismissConfirmed {
                ids,
                delete_worktrees,
            } => {
                if self.dismissing || ids.is_empty() {
                    return Vec::new();
                }
                self.dismissing = true;
                vec![Effect::Discard {
                    ids,
                    delete_worktrees,
                }]
            }
            Action::Dismissed {
                delete_worktrees,
                results,
            } => self.dismissed(delete_worktrees, results),
            Action::Back | Action::Page(page::Action::Back) => {
                let Some(page) = self.leave_page() else {
                    return Vec::new();
                };
                // The keyboard returns to the row it left, which a link to
                // the page may never have been on.
                if let Some(card) = self.card_of(page.id()) {
                    self.cursor = Some(Cursor::Card(card));
                    if self.cursor_line().is_none() && !self.unfolds(Fold::Old) {
                        self.old_unfolded = Some(true);
                        self.set_lines();
                    }
                }
                self.resume()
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
                        details: Some(design::failure_cause(&error).to_owned()),
                        warning: true,
                    }],
                    page::Action::Sent(_, Err(error)) => vec![Effect::Notice {
                        text: "Your feedback couldn’t be sent.".to_owned(),
                        details: Some(design::failure_cause(&error).to_owned()),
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
                let newer = page
                    .candidate()
                    .filter(|candidate| {
                        self.candidates
                            .iter()
                            .any(|listed| listed.id == candidate.id && listed != *candidate)
                    })
                    .cloned();
                if let Some(sessions) = page.sessions_changed() {
                    self.sessions = sessions;
                }
                if let Some(candidate) = newer {
                    self.replace(candidate);
                    self.reread(self.holds(Instant::now()));
                }
                effects.into_iter().map(Effect::Page).collect()
            }
            Action::Work(action) => vec![Effect::Work(action)],
        }
    }

    /// Changes what the list shows or its order, and remembers it.
    fn arranged(&mut self, change: impl FnOnce(&mut CandidatesDisplay)) -> Vec<Effect> {
        let mut display = self.display.clone();
        change(&mut display);
        self.set_display(&display);
        vec![Effect::SaveDisplay(display)]
    }

    /// Lists everything `filter` lets through from here on, answering the
    /// pull request filter to save, which the Worktrees view shares, where
    /// that lets go of one.
    fn widen(&mut self, filter: Filter) -> Option<Effect> {
        self.menu = None;
        let saved = (self.filter.pull_requests != filter.pull_requests)
            .then_some(Effect::SavePullRequestFilter(filter.pull_requests));
        self.filter = filter;
        saved
    }

    /// Shows only this work, from elsewhere in the window, letting go of
    /// whatever else narrowed the list and leaving an open page.
    pub fn show_only(&mut self, only: Only) -> Vec<Effect> {
        self.now_ms = now_ms();
        self.touched = Some(Instant::now());
        self.leave_page();
        self.cursor = None;
        let mut filter = Filter::default();
        let chat = match only {
            Only::Project(project) => {
                filter.project = Some(project);
                None
            }
            Only::Conversation(id) => Some(
                self.chat
                    .take()
                    .filter(|chat| chat.id == id)
                    .unwrap_or_else(|| Chat {
                        id,
                        name: String::new(),
                        provider: None,
                        work: None,
                    }),
            ),
        };
        let saved = self.widen(filter);
        self.chat = chat;
        self.show_afresh();
        let mut effects = self.resume();
        effects.extend(saved);
        effects
    }

    /// The conversation whose work is shown, for the application to watch
    /// and hand over with [`Self::show_chat`].
    pub fn chat(&self) -> Option<TerminalId> {
        self.chat.as_ref().map(|chat| chat.id)
    }

    /// Takes what the conversation shown is called now, while its pane is
    /// there to say, and what it did.
    pub fn show_chat(
        &mut self,
        named: Option<(&str, Provider)>,
        work: Option<&Arc<ConversationPullRequests>>,
    ) {
        let held = self.holds(Instant::now());
        let Some(chat) = &mut self.chat else {
            return;
        };
        if let Some((name, provider)) = named {
            if chat.name != name {
                name.clone_into(&mut chat.name);
            }
            chat.provider = Some(provider);
        }
        // What the daemon said last stands until it says something else. It
        // names nothing before it has read what the chat wrote.
        let Some(work) = work.filter(|work| {
            let unread = work.transcript == TranscriptCoverage::Pending
                && work.pull_requests.is_empty()
                && work.worktrees.is_empty();
            !unread && chat.work.as_ref() != Some(*work)
        }) else {
            return;
        };
        let first = chat.work.replace(Arc::clone(work)).is_none();
        self.reread(held && !first);
        if first && self.cursor.is_none() {
            // At the top of a list that was empty: nothing to scroll to.
            drop(self.resume());
        }
    }

    /// Works out and lists what is shown now, after it stopped or started
    /// being one conversation's.
    fn show_afresh(&mut self) {
        self.merged_unfolded = None;
        self.old_unfolded = None;
        self.reread(false);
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

    /// The visit of the page shown, which its effects' answers name.
    pub fn page_visit(&self) -> Option<u64> {
        self.page.is_some().then_some(self.visit)
    }

    /// Opens a candidate's page whether or not the list has it yet, as a
    /// link from elsewhere in the window does.
    pub fn open_page(&mut self, id: CandidateId) -> Vec<Effect> {
        self.now_ms = now_ms();
        if let Some(page) = self.page.as_mut().filter(|page| page.id() == id) {
            return page.refresh().into_iter().map(Effect::Page).collect();
        }
        self.leave_page();
        self.menu = None;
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

    /// The work a candidate was filed from, where the list has it.
    fn card_of(&self, id: CandidateId) -> Option<CardRef> {
        self.rows
            .iter()
            .find(|row| {
                row.filed
                    .is_some_and(|filed| self.candidates[filed].id == id)
            })
            .map(|row| row.card.clone())
    }

    /// Takes one candidate as the daemon now has it.
    fn replace(&mut self, candidate: Candidate) {
        if let Some(index) = self
            .candidates
            .iter()
            .position(|listed| listed.id == candidate.id)
        {
            self.summaries[index] = summary(&candidate);
            self.candidates[index] = candidate;
        }
    }

    /// Whether there is everything a first look at the list needs: the
    /// board, what was filed or that it can't be read, and what the
    /// conversation shown did. Drawn sooner, its rows would move as the rest
    /// arrived.
    fn ready(&self) -> bool {
        self.board.is_some()
            && (self.list.loaded() || self.list.error().is_some())
            && self.chat.as_ref().is_none_or(|chat| chat.work.is_some())
    }

    /// Scrolling the list is doing something here, though it sends nothing.
    fn note_scroll(&mut self) {
        if self.scrolled.take() {
            self.touched = Some(Instant::now());
        }
    }

    /// Whether the rows hold their places as the work changes: while some
    /// are selected, and for a while after the person did anything here.
    fn holds(&self, now: Instant) -> bool {
        self.ready()
            && (!self.selection.is_empty()
                || self
                    .touched
                    .is_some_and(|at| now.saturating_duration_since(at) < SETTLED))
    }

    /// Works the rows out again from the board and what was filed. With
    /// `held`, those listed stay where they are.
    fn reread(&mut self, held: bool) {
        // What a conversation merged is listed while it is all there is, and
        // stays so under the person when more comes.
        if held && self.chat.is_some() && !self.filter.narrows() {
            for fold in [Fold::Merged, Fold::Old] {
                if self.unfolds(fold) && !self.listing.folded(fold).is_empty() {
                    *self.unfolded(fold) = Some(true);
                }
            }
        }
        let standing = held.then(|| self.listing.standing(&self.rows));
        let was_at = self.cursor_line();
        self.rows = self
            .board
            .as_ref()
            .map(|board| rows::rows(board, &self.candidates, &self.summaries))
            .unwrap_or_default();
        if let Some(chat) = &self.chat
            && let Some(work) = &chat.work
            && let Some(board) = &self.board
        {
            rows::show_conversation(&mut self.rows, board, work);
        }
        if !self.selection.is_empty() {
            self.selection
                .retain(&self.rows.iter().map(|row| &row.card).collect());
        }
        self.arrange(standing);
        // The keyboard stays where it was when its row leaves the board.
        if self.cursor.is_some() && self.cursor_line().is_none() {
            self.cursor = was_at
                .and_then(|line| self.stops().take_while(|stop| *stop <= line).last())
                .and_then(|line| self.cursor_at(line));
        }
    }

    /// Lists the rows afresh, in answer to someone who asked for others.
    fn relist(&mut self) {
        // Rows folded away for being all there was show again when they are
        // for another filter.
        for unfolded in [&mut self.merged_unfolded, &mut self.old_unfolded] {
            if *unfolded == Some(false) {
                *unfolded = None;
            }
        }
        self.arrange(None);
        if self.cursor_line().is_none() {
            self.cursor = None;
        }
    }

    /// Puts the rows the filter lets through in order, around those of
    /// `standing`.
    fn arrange(&mut self, standing: Option<Standing>) {
        self.listing = self
            .board
            .as_ref()
            .map(|board| {
                Listing::of(
                    &self.rows,
                    board,
                    &self.filter,
                    &self.display,
                    standing.as_ref(),
                )
            })
            .unwrap_or_default();
        self.counts = Counts::of(&self.rows, &self.filter);
        self.figures = Figures::of(&self.rows, &self.listing);
        self.several_projects = self.listing.several_projects(&self.rows);
        self.set_lines();
    }

    fn unfolded(&mut self, fold: Fold) -> &mut Option<bool> {
        match fold {
            Fold::Merged => &mut self.merged_unfolded,
            Fold::Old => &mut self.old_unfolded,
        }
    }

    fn unfolds(&self, fold: Fold) -> bool {
        match fold {
            Fold::Merged => self.merged_unfolded,
            Fold::Old => self.old_unfolded,
        }
        .unwrap_or_else(|| {
            self.listing.groups.is_empty() && (self.filter.narrows() || self.chat.is_some())
        })
    }

    fn set_lines(&mut self) {
        self.lines = rows::lines(&self.listing, |fold| self.unfolds(fold));
        self.keys = self
            .lines
            .iter()
            .map(|line| match line {
                Line::Group(group) => heading_key(&self.listing.groups[*group].key),
                Line::Row(row) => self.rows[*row].widget_key(),
                Line::Fold(fold) => fold_key(*fold),
            })
            .collect();
        self.shown = self
            .lines
            .iter()
            .filter_map(|line| match line {
                Line::Row(row) if self.rows[*row].selectable() => {
                    Some(self.rows[*row].card.clone())
                }
                Line::Row(_) | Line::Group(_) | Line::Fold(_) => None,
            })
            .collect();
    }

    /// The lines the keyboard stops on: all but the groups' names.
    fn stops(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, line)| !matches!(line, Line::Group(_)))
            .map(|(index, _)| index)
    }

    /// Where a keyboard that has not moved yet starts: on work, rather than
    /// on the line that folds it away.
    fn first_stop(&self) -> Option<usize> {
        self.lines
            .iter()
            .position(|line| matches!(line, Line::Row(_)))
            .or_else(|| self.stops().next())
    }

    /// Where the keyboard is among the lines, while its row is listed.
    fn cursor_line(&self) -> Option<usize> {
        let cursor = self.cursor.as_ref()?;
        self.lines.iter().position(|line| match (line, cursor) {
            (Line::Row(row), Cursor::Card(card)) => self.rows[*row].card == *card,
            (Line::Fold(line), Cursor::Fold(cursor)) => line == cursor,
            _ => false,
        })
    }

    fn cursor_at(&self, line: usize) -> Option<Cursor> {
        match self.lines[line] {
            Line::Row(row) => Some(Cursor::Card(self.rows[row].card.clone())),
            Line::Fold(fold) => Some(Cursor::Fold(fold)),
            Line::Group(_) => None,
        }
    }

    /// The line a key acts on: the keyboard's, or the first before it has
    /// moved. None while a page covers the list, or before it is drawn.
    fn current(&self) -> Option<(usize, Line)> {
        if self.page.is_some() || !self.ready() {
            return None;
        }
        let line = self.cursor_line().or_else(|| self.first_stop())?;
        Some((line, self.lines[line]))
    }

    /// Gives the list the keyboard, on the row it was last on.
    fn resume(&mut self) -> Vec<Effect> {
        match self.current() {
            Some((line, _)) => self.go_to(line),
            None => Vec::new(),
        }
    }

    /// Moves the keyboard to a line, where a later range starts.
    fn go_to(&mut self, line: usize) -> Vec<Effect> {
        let Some(cursor) = self.cursor_at(line) else {
            return Vec::new();
        };
        let control = match &cursor {
            Cursor::Card(card) => {
                self.selection.anchor_at(card);
                row_id(card)
            }
            Cursor::Fold(fold) => fold_id(*fold),
        };
        self.cursor = Some(cursor);
        vec![Effect::Reveal(control)]
    }

    fn step(&mut self, step: isize) -> Vec<Effect> {
        if self.page.is_some() || !self.ready() {
            return Vec::new();
        }
        let stops: Vec<_> = self.stops().collect();
        let Some(last) = stops.len().checked_sub(1) else {
            return Vec::new();
        };
        let at = self
            .cursor_line()
            .and_then(|line| stops.binary_search(&line).ok());
        let next = match at {
            Some(at) => stops[at.saturating_add_signed(step).min(last)],
            // The first key finds the first row, but for End.
            None if step == isize::MAX => stops[last],
            None => self.first_stop().unwrap_or(stops[0]),
        };
        self.go_to(next)
    }

    /// Shift with an arrow: every row from the one the keyboard was on when
    /// Shift went down to the one it reaches joins the selection, and going
    /// back lets go of those it leaves.
    fn extend(&mut self, step: isize) -> Vec<Effect> {
        if self.selection.sweeping_from().is_none()
            && let Some(Cursor::Card(card)) = &self.cursor
            && self.shown.contains(card)
        {
            self.selection.begin_range(card);
        }
        let effects = self.step(step);
        if !effects.is_empty()
            && let Some(card) = self.swept_to().cloned()
        {
            if self.selection.sweeping_from().is_none() {
                self.selection.begin_range(&card);
            }
            self.selection.sweep_to(&card, &self.shown);
        }
        effects
    }

    /// The last row the keyboard has swept: the one it is on, or where that
    /// line can't be selected, such as one that folds rows away, the row it
    /// passed to get there.
    fn swept_to(&self) -> Option<&CardRef> {
        let to = self.cursor_line()?;
        let row = |line: &Line| match line {
            Line::Row(row) => Some(&self.rows[*row])
                .filter(|row| row.selectable())
                .map(|row| &row.card),
            Line::Group(_) | Line::Fold(_) => None,
        };
        let Some(from) = self.selection.sweeping_from() else {
            return row(&self.lines[to]);
        };
        if self.lines[to..]
            .iter()
            .filter_map(row)
            .any(|card| card == from)
        {
            self.lines[to..].iter().find_map(row)
        } else {
            self.lines[..=to].iter().rev().find_map(row)
        }
    }

    /// Opens a row's work, leaving the keyboard on the row.
    fn open(&mut self, card: CardRef) -> Vec<Effect> {
        self.menu = None;
        self.selection.anchor_at(&card);
        self.cursor = Some(Cursor::Card(card.clone()));
        // The window finds what else there is to open by its card.
        let closed = self
            .rows
            .iter()
            .find(|row| row.card == card)
            .and_then(|row| {
                let listed = self.listed(row);
                listed
                    .map(|listed| (listed.number, listed.url()))
                    .or_else(|| {
                        let pull_request = row.stands_for(self.item(row)?)?;
                        (!row.pull_request).then(|| (pull_request.number, pull_request.url.clone()))
                    })
            });
        vec![match closed {
            Some((number, url)) => Effect::OpenPullRequest {
                project: card.project,
                number,
                url,
            },
            None => Effect::Show(card),
        }]
    }

    /// A row's card on the board.
    fn item(&self, row: &Row) -> Option<&crate::work::Item> {
        self.board.as_ref()?.items.get(row.item?)
    }

    /// A row's pull request as the conversation shown lists it, where the
    /// board has no card for it.
    fn listed(&self, row: &Row) -> Option<&crate::work::ConversationPullRequest> {
        let work = self.chat.as_ref()?.work.as_ref()?;
        work.pull_requests.get(row.listed?)
    }

    /// Leaves the keyboard on the row a press just acted on, so that no key
    /// goes to another that had it.
    fn left_on(&self) -> Option<Effect> {
        match &self.cursor {
            Some(Cursor::Card(card)) => Some(Effect::LeaveKeyboardOn(row_id(card))),
            Some(Cursor::Fold(_)) | None => None,
        }
    }

    /// Selects a row or takes it out, or with Shift held, selects from the
    /// last row toggled or opened, as a file list does. The keyboard carries
    /// on from there.
    fn check(&mut self, card: CardRef) -> Vec<Effect> {
        let selectable = self
            .rows
            .iter()
            .any(|row| row.card == card && row.selectable());
        if selectable && self.modifiers.shift() {
            self.selection.extend_to(&card, &self.shown);
        } else if selectable {
            self.selection.toggle(&card);
        }
        self.cursor = Some(Cursor::Card(card));
        self.left_on().into_iter().collect()
    }

    /// The keyboard's modifiers, which decide what a click on a row does.
    pub fn set_modifiers(&mut self, modifiers: iced::keyboard::Modifiers) {
        self.modifiers = modifiers;
    }

    /// The work selected: what is listed, in the list's order, then any the
    /// filter hides.
    pub fn selected(&self) -> Vec<CardRef> {
        self.selected_rows()
            .into_iter()
            .map(|row| row.card.clone())
            .collect()
    }

    /// The rows selected: those listed, in order, then any the filter hides.
    fn selected_rows(&self) -> Vec<&Row> {
        if self.selection.is_empty() {
            return Vec::new();
        }
        let mut hidden = vec![true; self.rows.len()];
        let mut order = Vec::with_capacity(self.rows.len());
        for line in &self.lines {
            if let Line::Row(row) = line {
                hidden[*row] = false;
                order.push(*row);
            }
        }
        order.extend((0..self.rows.len()).filter(|row| hidden[*row]));
        order
            .into_iter()
            .map(|row| &self.rows[row])
            .filter(|row| self.selection.contains(&row.card))
            .collect()
    }

    /// The selected work that was filed for review and is in a state
    /// `admits`, in the list's order.
    fn targets(&self, admits: fn(&CandidateState) -> bool) -> Vec<&Candidate> {
        self.selected_rows()
            .into_iter()
            .filter_map(|row| self.candidates.get(row.filed?))
            .filter(|candidate| admits(&candidate.state))
            .collect()
    }

    /// Takes the daemon's answers to a dismissal: the candidates it
    /// dismissed leave the selection, and those it refused stay, so the
    /// person can try them again.
    fn dismissed(&mut self, delete_worktrees: bool, results: Dismissals) -> Vec<Effect> {
        self.dismissing = false;
        let held = self.holds(Instant::now());
        let total = results.len();
        let mut dismissed = Vec::new();
        let mut refused = Vec::new();
        for (id, result) in results {
            match result {
                Ok(candidate) => {
                    self.selection.remove(&rows::card(&candidate));
                    if delete_worktrees && !candidate.worktree_gone {
                        dismissed.push(id);
                    }
                    self.replace(*candidate);
                }
                Err(error) => {
                    let title = self
                        .candidates
                        .iter()
                        .find(|candidate| candidate.id == id)
                        .map_or_else(
                            || "A candidate".to_owned(),
                            |candidate| format!("“{}”", candidate.title),
                        );
                    refused.push((title, error));
                }
            }
        }
        self.reread(held);
        let done = total - refused.len();
        let and = if dismissed.is_empty() {
            ""
        } else {
            ", deleting their worktrees"
        };
        let text = if refused.is_empty() {
            format!("Dismissed {}{and}", candidates(done))
        } else {
            format!("Dismissed {done} of {}{and}", candidates(total))
        };
        let warning = !refused.is_empty();
        // One reason is enough to act on; a whole list of them would bury
        // the notice, and the refused rows stay selected to look at. Its
        // sentence joins the summary, and any report it keeps goes beneath.
        let (text, details) = if let Some((title, error)) = refused.first() {
            let (reason, report) = design::failure_parts(error);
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
        // A read that started before the batch finished would bring back
        // rows as they were; a new one supersedes it, and shows what the
        // daemon made of every row, including any whose answer was lost.
        self.list.cancel();
        effects.extend(self.read());
        effects
    }

    /// The projects there is work in, as the sidebar orders them, with how
    /// much of it is recent.
    fn projects(&self) -> Vec<(&Path, usize)> {
        let mut counts: HashMap<&Path, usize> = HashMap::new();
        for row in self.rows.iter().filter(|row| row.shown) {
            *counts.entry(row.card.project.as_path()).or_default() +=
                usize::from(!row.old && !row.merged);
        }
        let mut projects: Vec<_> = self
            .board
            .iter()
            .flat_map(|board| &board.projects)
            .filter_map(|project| counts.remove_entry(project.repository.as_path()))
            .collect();
        // Work filed from projects that aren't open here.
        let mut others: Vec<_> = counts.into_iter().collect();
        others.sort_unstable();
        projects.extend(others);
        projects
    }

    /// The key the view answers while it has the keyboard and nothing in it
    /// took the key. The arrows, Home and End walk the list, selecting with
    /// Shift; Enter opens the row, Space selects it, Ctrl+A selects every
    /// row listed and Escape clears the selection, then shows everyone's work
    /// beside a conversation's. On a candidate's page, Escape goes back and
    /// `c` writes feedback.
    pub fn key(&self, event: &iced::keyboard::Event) -> Option<Action> {
        use iced::keyboard::{Event, Key, key::Named};
        let Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        if self.menu.is_some() || (self.page.is_none() && !self.ready()) {
            return None;
        }
        let key = key.as_ref();
        let command = modifiers.control() || modifiers.logo();
        if self.page.is_none() && command && !modifiers.alt() && !modifiers.shift() {
            return (matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("a"))
                && !self.shown.is_empty())
            .then_some(Action::SelectAll);
        }
        if command || modifiers.alt() {
            return None;
        }
        if let Some(page) = &self.page {
            return match key {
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
        let step = match key {
            Key::Named(Named::ArrowDown) => Some(1),
            Key::Named(Named::ArrowUp) => Some(-1),
            Key::Named(Named::End) => Some(isize::MAX),
            Key::Named(Named::Home) => Some(isize::MIN),
            _ => None,
        };
        if let Some(step) = step {
            return Some(if modifiers.shift() {
                Action::Extend(step)
            } else {
                Action::Step(step)
            });
        }
        match key {
            Key::Character(" ") => Some(Action::ToggleCurrent),
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            Key::Named(Named::Escape) if !self.selection.is_empty() => Some(Action::ClearSelection),
            Key::Named(Named::Escape) if self.chat.is_some() => {
                Some(Action::ShowRest { typing: false })
            }
            _ => None,
        }
    }

    /// Draws the list or the page open over it. `work` is the Work board's
    /// own state, which knows what its cards' facts still hold and what the
    /// daemon could not read.
    pub fn view<'a>(
        &'a self,
        work: &'a work_ui::State,
        modal_open: bool,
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
        list::View {
            state: self,
            work,
            modal_open,
            daemon_health,
        }
        .view()
    }
}

/// The control a row is, for the keyboard to move to: the same node in every
/// snapshot, so a screen reader hears focus move only when the keyboard
/// moves it.
fn row_id(card: &CardRef) -> widget::Id {
    option_id(format!("candidates.row.{:016x}", card.widget_key()))
}

/// The control that folds rows of a kind away, likewise.
fn fold_id(fold: Fold) -> widget::Id {
    option_id(match fold {
        Fold::Merged => "candidates.merged",
        Fold::Old => "candidates.old",
    })
}

/// The identity of a fold's line among the list's widgets.
fn fold_key(fold: Fold) -> u64 {
    match fold {
        Fold::Merged => 1,
        Fold::Old => 0,
    }
}

/// The identity of a group's name among the list's widgets.
fn heading_key(group: &GroupKey) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    group.hash(&mut hasher);
    hasher.finish()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The session that filed a candidate, or another of the same agent's.
fn author<'a>(candidate: &Candidate, sessions: &'a [Session]) -> Option<&'a Session> {
    let author = candidate.author.as_ref()?;
    sessions
        .iter()
        .find(|session| session.id == author.session)
        .or_else(|| {
            sessions
                .iter()
                .find(|session| session.lineage == author.lineage.0)
        })
}

/// The name a candidate's author goes by: its session's title while the
/// daemon lists it.
fn author_name(candidate: &Candidate, sessions: &[Session]) -> Option<String> {
    candidate.author.as_ref()?;
    Some(
        author(candidate, sessions)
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

/// The branch a candidate is on, and the base it would merge into.
pub fn branches(candidate: &Candidate) -> String {
    format!(
        "{} → {}",
        crate::work::branch_name(&candidate.branch).to_string_lossy(),
        git::short_ref(&candidate.base_branch)
    )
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

/// What tests look at and do that the application never needs to.
#[cfg(any(test, feature = "test-support"))]
impl State {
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
    pub fn age_list(&mut self, by: Duration) {
        self.list.age(by);
    }

    /// Makes the open page's read `by` older than it is.
    pub fn age_page(&mut self, by: Duration) {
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
            (rows::is_open(&candidate.state), candidate.created_ms)
                > (rows::is_open(&known.state), known.created_ms)
        });
        if replace {
            by_worktree.insert(candidate.worktree.clone(), Arc::new(candidate.clone()));
        }
    }
    by_worktree
}
