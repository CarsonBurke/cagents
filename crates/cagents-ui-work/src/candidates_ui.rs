//! Candidates: every branch in progress and every open pull request, as one
//! list across projects to go through, pick from and act on. What an agent
//! filed for review is the same work under a title and description of its own,
//! and has a page, where the user reads what changed, tells the agent what to
//! do next, and opens the pull request or dismisses it. Another branch opens
//! on the same page, with only what Git has to say of it ([`branch`]).
//!
//! The daemon owns all of it. The branches and pull requests are the Work
//! board's ([`crate::work_ui`]), which the daemon pushes; what was filed is
//! read on a schedule. Every read and every Git command runs where the
//! application sends it, off the update thread, and comes back as an
//! [`Action`]: the view never blocks to learn anything.

pub mod branch;
pub mod git;
mod list;
mod outbox;
pub mod page;
mod rows;
pub mod selection;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{Element, iced, widget};

pub use branch::{BranchKey, BranchPage};
pub use page::{COMPOSER_ID, Destination, Draft, Outgoing, Page, PageTab, TIMELINE_PAGE};
pub use selection::Selection;

use rows::{Counts, Figures, Filter, Fold, Line, Listing, Row, Standing};

use crate::{
    agent::{ActivityState, Provider},
    candidates::{
        Candidate, CandidateId, FeedbackDelivery, FeedbackReceipt, Revision,
        State as CandidateState, UnsentFeedback,
        items::{ItemRef, Look},
        steward,
    },
    chat::unfinished::{CUT_OFF, Fact},
    design,
    interaction::{Ends, ListStep, latin_key},
    live_read::{LiveRead, Ticket},
    model::{ChannelId, TerminalId},
    settings::PullRequestFilter,
    sidebar::{ProjectCommand, RowDeletion, SidebarEditor, SidebarProject},
    steward_ui,
    ui_controls::{Icon, listbox::option_id},
    work::{Board, Forge, WorkSession as _},
    work_ui::{self, CardRef},
};

/// The field that filters the list.
pub const FILTER_ID: &str = "candidates.filter";
/// The scrolled list of candidates, which the keyboard walks.
pub const LIST_ID: &str = "candidates.list";
const PROJECT_CONTROL_ID: &str = "candidates.project";
const REVIEWS_CONTROL_ID: &str = "candidates.reviews";
/// The most filed candidates the list reads, a page at a time.
pub const MAX_LISTED: usize = 1_000;
/// How often what was filed is checked while it, or a view linking to it, is
/// on screen. A check is one small revision request; the candidates
/// themselves are read only when the revision moved. It matches how often
/// the daemon looks at the candidates' branches and sessions while someone
/// asks.
pub const LIST_POLL: Duration = Duration::from_secs(10);
/// How long the rows hold their places while a pull request opened from here
/// is read, whose place the next one goes on from.
const READING: Duration = Duration::from_secs(60 * 60);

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

/// What keeps an agent from finishing its work, other than a question for the
/// person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halt {
    /// Its account has no usage left, as
    /// [`crate::usage_limit::out_of_usage`] says it.
    OutOfUsage {
        words: String,
        /// Whether it goes on by itself once there is some again.
        goes_on: bool,
    },
    /// It stopped before it was done, and nobody asked it to.
    Stopped(Fact),
}

impl Halt {
    /// Orders halts from the one that matters least: a usage limit, then the
    /// agents that stopped, by when.
    fn stopped_at(&self) -> (bool, Option<u64>) {
        match self {
            Self::OutOfUsage { .. } => (false, None),
            Self::Stopped(fact) => (true, fact.at_ms),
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
    /// The pull requests that wait for the person's review, their projects in
    /// the sidebar's order.
    pub reviews: Vec<Review>,
}

/// A pull request that waits for the person's review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// The project's key.
    pub project: PathBuf,
    pub number: u64,
    pub title: String,
    pub url: String,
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
            facts
                .reviews
                .extend(project.reviews_to_give().map(|pr| Review {
                    project: project.repository.clone(),
                    number: pr.number,
                    title: pr.title.clone(),
                    url: pr.url.to_string(),
                }));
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
    looks: Option<Looks>,
}

/// The person's last look at each branch and pull request asked about, or
/// `None` for one they never looked at.
pub type Looks = HashMap<ItemRef, Option<Look>>;

/// Work the person has seen as it is now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    /// Branches and pull requests, each with the look that saw all the list
    /// knew of it: its commit, and when that was last read.
    pub items: Vec<(ItemRef, Look)>,
    /// What was filed, each with when it last changed.
    pub filed: Vec<(CandidateId, u64)>,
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
            looks: None,
        }
    }

    /// Adds the person's last looks at [`State::items`], or `None` where the
    /// daemon can't say.
    pub fn with_looks(self, looks: Option<Looks>) -> Self {
        Self { looks, ..self }
    }
}

/// What a row's last look is kept under. A pull request's is named by itself:
/// a look at the worktree it came from didn't show its page.
fn look_name(row: &Row, item: &crate::work::Item) -> ItemRef {
    let mut name = ItemRef::of(item);
    if row.pull_request && name.pull_request.is_some() {
        name.project = PathBuf::new();
    }
    name
}

/// The commit that opening a row shows: the one pushed to its open pull
/// request, or else the one its branch is at.
fn shown_commit<'a>(row: &Row, item: &'a crate::work::Item) -> Option<&'a str> {
    match &item.pull_request {
        Some(pull_request) if row.pull_request => Some(&pull_request.head_oid),
        _ => item.head.as_ref().map(|head| head.oid.as_str()),
    }
}

/// When the newest change to an uncommitted file of `item` was made.
fn last_edited(item: &crate::work::Item) -> Option<u64> {
    item.dirty.as_ref()?.newest_modified_at_unix_ms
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
    /// Shows the work that the choices in the header leave out: see
    /// [`State::elsewhere`].
    ShowElsewhere,
    /// The pull requests that wait for the person's review, to choose from.
    ReviewsMenu(bool),
    /// Opens one of them.
    OpenReview(Review),
    /// Lists the rows one line at the end is for, or folds them away.
    Fold(Fold, bool),
    /// Escape closed an open menu: focus goes back to what opened it.
    Dismiss(widget::Id),
    /// Reads what was filed and the open page again now: Try again, or a
    /// change made here that they should show.
    Refresh,
    /// Reads what was filed and the open page when each is due: their
    /// schedule.
    Tick,
    /// The pointer came over the list, or left it.
    Pointed(bool),
    /// The answer to a read of what was filed: `None` when the revision it
    /// checked first was the one last read.
    Listed(Ticket, Result<Option<Listed>, String>),
    /// The keyboard moves through the list.
    Step(ListStep),
    /// The keyboard moves through the list, selecting what it passes.
    Extend(ListStep),
    /// Opens the work under the keyboard, or the line that folds rows away.
    OpenCurrent,
    /// Selects the row under the keyboard, or takes it out.
    ToggleCurrent,
    /// As [`Self::ToggleCurrent`], for the row Tab took the keyboard to.
    ToggleRow(CardRef),
    /// A row was clicked: it opens, or with Ctrl or Shift held, selects.
    Click(CardRef),
    /// A row's own mark was pressed: adds the row to the selection or takes
    /// it out, and does the same to the rows a drag from there passes.
    Check(CardRef),
    /// That drag now goes from the row it began on to this one.
    CheckTo(CardRef),
    /// The button that pressed the mark was let go.
    CheckEnd,
    /// A project's own mark: the same for every row listed under it.
    CheckProject(PathBuf),
    /// The mark of a line that folds rows away: lists and selects all of
    /// them, or takes them out again.
    CheckFold(Fold),
    /// Selects every row listed.
    SelectAll,
    ClearSelection,
    /// Asks to dismiss what is selected and still open.
    DismissSelected,
    /// What a row's own menu does with its work.
    OnRow(CardRef, RowCommand),
    /// Asks to delete the worktrees of the branches selected.
    DeleteSelected,
    /// Opens the chat of the agent on a row that waits for the person or
    /// stopped.
    OpenChat(TerminalId),
    /// The person says the selected rows' stopped agents left nothing to do.
    SettleSelected,
    /// The person says they need not open the selected rows.
    ReadSelected,
    /// The daemon's answer to that for these rows: those it refused, each
    /// with the reason, or why it took none of them.
    MarkedRead(Vec<CardRef>, Result<Vec<(CardRef, String)>, String>),
    /// Copies a comment that didn't surely arrive on work no longer listed.
    CopyComment(uuid::Uuid),
    /// Drops it.
    DiscardComment(uuid::Uuid),
    /// Whether the daemon remembered a look at work the person opened.
    LookKept(Result<(), String>),
    /// Puts the selected rows in the steward queue.
    StewardSelected(steward::Mode),
    /// Puts the row under the keyboard, or the selected ones, in the steward
    /// queue, or takes them off where they all wait in it already.
    ToggleSteward,
    /// What a row's menu offers for the steward queue.
    Steward(steward_ui::Command),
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
    /// What the parts this view takes from the Work board do: what the board
    /// says of itself.
    Work(Box<work_ui::Action>),
}

impl Action {
    /// Whether this only closes an open menu, which nothing ever needs to
    /// refuse.
    pub fn closes_menu(&self) -> bool {
        matches!(
            self,
            Self::ProjectMenu(false) | Self::ReviewsMenu(false) | Self::Dismiss(_)
        ) || matches!(self, Self::Work(action) if action.closes_details())
            || matches!(self, Self::Page(action) | Self::Answer(_, action) if action.closes_menu())
    }

    /// Whether this is a reply from work the application carried out, which
    /// a dialog never blocks.
    pub fn is_reply(&self) -> bool {
        matches!(
            self,
            Self::Listed(..)
                | Self::Answer(..)
                | Self::Dismissed { .. }
                | Self::MarkedRead(..)
                | Self::LookKept(..)
        ) || matches!(self, Self::Page(action) if action.is_reply())
    }
}

/// What a row's menu offers besides stewarding: the places its work is in, and
/// deleting its worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowCommand {
    /// Go to this chat or terminal in its worktree.
    OpenSession(TerminalId),
    OpenWorktree,
    /// Open its worktree in the editor of this id.
    OpenEditor(String),
    /// Show its worktree in the file manager.
    Reveal,
    OpenOnGitHub,
    OpenLinearIssue,
    CopyBranch,
    CopyPath,
    DeleteWorktree,
}

impl RowCommand {
    /// What it does for `item`, or nothing where that has no such place.
    fn effect(&self, item: &crate::work::Item) -> Option<work_ui::Effect> {
        use work_ui::Effect;
        let on_worktree = |command| {
            Some(Effect::OnWorktree {
                project: item.project.clone(),
                path: item.worktree.as_ref()?.path.clone(),
                command,
            })
        };
        match self {
            Self::OpenSession(session) => (item.sessions.iter())
                .any(|known| known.id == *session)
                .then_some(Effect::FocusSession(*session)),
            Self::OpenEditor(editor) => on_worktree(ProjectCommand::OpenEditor(editor.clone())),
            Self::Reveal => on_worktree(ProjectCommand::Reveal),
            Self::CopyPath => on_worktree(ProjectCommand::CopyPath),
            Self::OpenWorktree => Some(Effect::OpenWorktree {
                project: item.project.clone(),
                path: item.worktree.as_ref()?.path.clone(),
            }),
            Self::OpenOnGitHub => Some(Effect::OpenOnGitHub(
                item.pull_request.as_ref()?.url.clone(),
            )),
            Self::OpenLinearIssue => Some(Effect::OpenUrl(item.linear.as_ref()?.url.clone()?)),
            Self::CopyBranch => Some(Effect::Copy(work_ui::copy_branch(item)?.clone())),
            Self::DeleteWorktree => {
                on_worktree(ProjectCommand::Delete).filter(|_| rows::has_linked_worktree(item))
            }
        }
    }
}

/// What the window can do with the folder of a row's worktree.
#[derive(Debug, Clone, Copy, Default)]
pub struct Folders<'a> {
    /// The editors installed, which can each open it.
    pub editors: &'a [SidebarEditor],
    /// The device whose projects the window shows, if not this computer's.
    pub device: Option<&'a str>,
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
    /// Hand the Work board what one of its parts here was asked to do.
    Work(Box<work_ui::Action>),
    /// Do with work of the board what the board does with it.
    Board(work_ui::Effect),
    /// Remember the pull request filter.
    SavePullRequestFilter(PullRequestFilter),
    /// Read the daemon's revision of the candidates and, unless it is the
    /// one given, every candidate, a page at a time, the live sessions and
    /// the last looks at [`State::items`], then answer [`Action::Listed`] with this ticket.
    List(Ticket, Option<Revision>),
    /// What only a candidate's page asks for.
    Page(page::Effect),
    /// Ask the person to confirm dismissing these, with what goes with them,
    /// answering [`Action::DismissConfirmed`].
    ConfirmDismiss(Vec<Candidate>),
    /// Ask the person to confirm deleting the worktrees of these branches.
    ConfirmDelete(Vec<Clearable>),
    /// Open this agent's chat.
    OpenChat(TerminalId),
    /// Put this text on the clipboard.
    Copy(String),
    /// Tell the daemon the person is done with what these chats left.
    Settle(Vec<TerminalId>),
    /// Remember that the person opened this work. Nothing answers it.
    Opened(Read),
    /// Mark the work of each of these rows as read, whatever becomes of the
    /// others, answering [`Action::MarkedRead`].
    MarkRead(Vec<(CardRef, Read)>),
    /// Change the steward queue, or open the agent that works on it. Once the
    /// queue changed, [`State::steward_answered`] is told of these rows.
    Steward(steward_ui::Command, Vec<CardRef>),
    /// Dismiss each candidate, answering [`Action::Dismissed`].
    Discard {
        ids: Vec<CandidateId>,
        delete_worktrees: bool,
    },
    /// Delete the worktrees the confirmation named for these candidates,
    /// now dismissed, then say how the dismissal went: `text`, whether any
    /// worktree goes, what was `refused`, and which worktrees stay, with
    /// `details` as [`Effect::Notice`] has.
    DeleteWorktrees {
        dismissed: Vec<CandidateId>,
        text: String,
        refused: Option<String>,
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

/// A branch whose worktree the person asked to delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clearable {
    pub title: String,
    /// Its project and branch.
    pub detail: String,
    pub worktree: PathBuf,
}

/// The line of the list the keyboard is on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cursor {
    Card(CardRef),
    /// A line that folds rows away.
    Fold(Fold),
}

impl Cursor {
    fn control(&self) -> widget::Id {
        match self {
            Self::Card(card) => row_id(card),
            Self::Fold(fold) => fold_id(*fold),
        }
    }
}

/// Where on the board each chat and each worktree is, so that a row whose
/// agent stopped looks at that agent's work alone.
#[derive(Debug, Default)]
struct Places {
    chats: HashMap<TerminalId, Vec<usize>>,
    worktrees: HashMap<PathBuf, usize>,
}

impl Places {
    fn of(board: &Board) -> Self {
        let mut places = Self::default();
        for (at, item) in board.items.iter().enumerate() {
            for session in &item.sessions {
                places.chats.entry(session.id).or_default().push(at);
            }
            if let Some(tree) = &item.worktree {
                places.worktrees.entry(tree.path.clone()).or_insert(at);
            }
        }
        places
    }
}

#[derive(Debug, Default)]
pub struct State {
    /// The branches and pull requests there are, as the Work board has them.
    board: Option<Arc<Board>>,
    places: Places,
    /// What was filed for review, and what each of those says first.
    candidates: Vec<Candidate>,
    summaries: Vec<Option<String>>,
    /// The read of what was filed: in flight, when it last succeeded, and
    /// why it last failed while the list shows what was read before.
    list: ListRead,
    sessions: Vec<Session>,
    /// What keeps each chat's agent from finishing, by the chat.
    halts: HashMap<TerminalId, Halt>,
    /// The worktrees being deleted, and those that couldn't be, by path.
    deletions: HashMap<PathBuf, RowDeletion>,
    /// The steward queue, where the daemon has one, and which of its entries
    /// each row's work is.
    steward: steward_ui::Shared,
    stewarded: HashMap<CardRef, usize>,
    /// The person's last looks, where the daemon keeps them.
    looks: Option<Looks>,
    /// The rows that changed since the person last opened them.
    unread: HashSet<CardRef>,
    /// Whether the board has work whose last look is yet to be read.
    unasked: bool,
    /// The daemon refused to keep a look shown as taken, so its own account
    /// stands.
    look_refused: bool,
    facts: Facts,
    /// The agents a new chat can't be started on until the person installs
    /// them, signs in or turns them on.
    unusable: Vec<Provider>,
    /// The facts' projects revision, so they are read again only when the
    /// projects change.
    facts_revision: Option<u64>,
    /// All the work there is to go through, listed or not.
    rows: Vec<Row>,
    filter: Filter,
    /// Which work the person last chose to list by its pull request, as the
    /// settings keep it. The filter has what is listed, which is branches
    /// where there are no pull requests to list.
    kind: PullRequestFilter,
    /// What they chose for the project shown, to see whatever there is of it.
    /// Looking further afield stays on a kind the settings don't keep.
    chosen_kind: Option<PullRequestFilter>,
    /// Whether the rows were last put in order around those already listed,
    /// so that some may stand where they no longer belong.
    held: bool,
    /// The rows the filter lets through, in order.
    listing: Listing,
    /// What is drawn from top to bottom, and each line's identity among the
    /// list's widgets.
    lines: Vec<Line>,
    keys: Vec<u64>,
    /// The cards on those lines, in order, for ranges and select all.
    shown: Vec<CardRef>,
    counts: Counts,
    figures: Figures,
    several_projects: bool,
    /// Which rows folded away are listed, where the person chose. Until then
    /// they are only where the filter leaves nothing else.
    unfolded: HashMap<Fold, bool>,
    /// Whether the pointer is over the list, which holds the rows still.
    pointed: bool,
    /// Whether the rows have been listed with all a first look needs, after
    /// which their kind is the person's to change.
    listed: bool,
    /// When the pull request being read was opened from here.
    reading: Option<Instant>,
    /// How far down the list is and how tall its view, which it notes.
    scroll: Cell<(f32, f32)>,
    /// Where the list last drew its rows, which it notes, by their keys.
    row_places: crate::ui_controls::RowPlaces,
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
    /// Counts the branches opened, likewise.
    branch_visit: u64,
    /// What was written on each candidate's page and not sent, while the
    /// page is not shown.
    unsent: HashMap<CandidateId, page::Unsent>,
    /// Comments sent to the agents that made pull requests.
    outbox: outbox::Outbox,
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
                pull_requests: self.kind,
                ..Filter::default()
            },
            kind: self.kind,
            local: self.local,
            theme: self.theme,
            list,
            // Answers to the pages of before name visits that stay outdated.
            visit: self.visit,
            branch_visit: self.branch_visit,
            unsent,
            outbox: std::mem::take(&mut self.outbox),
            halts: std::mem::take(&mut self.halts),
            deletions: std::mem::take(&mut self.deletions),
            steward: self.steward.take(),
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

    /// Takes which work the settings list by its pull request.
    pub fn set_pull_request_filter(&mut self, filter: PullRequestFilter) {
        if self.kind != filter {
            self.kind = filter;
            self.chosen_kind = None;
            self.filter.pull_requests = self.kind_to_list();
            self.relist();
        }
    }

    /// Lists the kind of work the person chose, whether or not there is any.
    fn choose_kind(&mut self, filter: PullRequestFilter) {
        self.chosen_kind = Some(filter);
        if self.filter.pull_requests != filter {
            self.filter.pull_requests = filter;
            self.relist();
        }
    }

    /// The kind chosen last, or branches where the project shown has those
    /// and no pull request, unless the person asked to see that it has none.
    fn kind_to_list(&self) -> PullRequestFilter {
        if let Some(chosen) = self.chosen_kind {
            return chosen;
        }
        let shown =
            || (self.rows.iter()).filter(|row| self.filter.has_project(row) && !row.is_finished());
        let only_branches = self.kind == PullRequestFilter::With
            && shown().next().is_some()
            && !shown().any(|row| row.pull_request)
            && !self.reads_pull_requests()
            && !self.misses_pull_requests();
        if only_branches {
            PullRequestFilter::Without
        } else {
            self.kind
        }
    }

    /// Whether the pull requests of a project shown haven't been read yet.
    fn reads_pull_requests(&self) -> bool {
        self.shows_project_where(|project| {
            project.forge == Forge::Pending && project.scan_error.is_none()
        })
    }

    /// Whether GitHub couldn't be read for a project shown.
    fn misses_pull_requests(&self) -> bool {
        self.shows_project_where(|project| matches!(project.forge, Forge::Unavailable { .. }))
    }

    fn shows_project_where(&self, is: impl Fn(&crate::work::Project) -> bool) -> bool {
        let only = self.filter.project.as_ref();
        self.board
            .iter()
            .flat_map(|board| &board.projects)
            .filter(|project| only.is_none_or(|only| *only == project.repository))
            .any(is)
    }

    /// Where the work is that the list has none of, and how much there is:
    /// what is left out for its kind or because no agent is on it, and else
    /// what the other projects have.
    fn elsewhere(&self) -> Option<(Filter, usize)> {
        let here = &self.filter;
        let other = match here.pull_requests {
            PullRequestFilter::Without => PullRequestFilter::With,
            PullRequestFilter::With => PullRequestFilter::Without,
            PullRequestFilter::Any => PullRequestFilter::Any,
        };
        [here.project.clone(), None]
            .into_iter()
            .flat_map(|project| {
                [
                    (here.worked_on, here.pull_requests),
                    (here.worked_on, other),
                    (false, here.pull_requests),
                    (false, other),
                ]
                .map(|(worked_on, pull_requests)| Filter {
                    project: project.clone(),
                    pull_requests,
                    worked_on,
                    query: here.query.clone(),
                })
            })
            .map(|place| {
                let found = place.finds(&self.rows);
                (place, found)
            })
            .find(|(_, found)| *found > 0)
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

    /// Takes what keeps each chat's agent from finishing. The rows look it up
    /// as they are drawn, so none is worked out again.
    pub fn set_halts(&mut self, halts: HashMap<TerminalId, Halt>) {
        self.halts = halts;
    }

    /// What keeps each chat's agent from finishing, as last handed over.
    pub fn halted(&self) -> &HashMap<TerminalId, Halt> {
        &self.halts
    }

    /// Takes which worktrees are being deleted or couldn't be, by path. Work
    /// whose worktree goes is no longer among what is selected.
    pub fn set_deletions(&mut self, deletions: HashMap<PathBuf, RowDeletion>) {
        self.deletions = deletions;
        let going: Vec<_> = self
            .rows
            .iter()
            .filter(|row| self.selection.contains(&row.card) && self.deletes_worktree(row))
            .map(|row| row.card.clone())
            .collect();
        self.let_go(&going);
    }

    /// What became of deleting the worktree of `row`'s work.
    fn deletion(&self, row: &Row) -> Option<&RowDeletion> {
        self.deletions.get(&self.item(row)?.worktree.as_ref()?.path)
    }

    /// Worktrees whose rows have room to explain a refusal here. A folded,
    /// filtered, offscreen or covered row can't take the place of a notice.
    pub fn deletion_rows_in_view(&self) -> impl Iterator<Item = &Path> {
        let lines: &[_] = if self.page.is_none() && self.ready() {
            &self.lines
        } else {
            &[]
        };
        let (top, view) = self.scroll.get();
        let places = self.row_places.borrow();
        lines.iter().zip(&self.keys).filter_map(move |(line, key)| {
            let Line::Row(row) = line else { return None };
            let &(start, end) = places.get(key)?;
            if start < top || end + list::failure_growth() > top + view {
                return None;
            }
            Some(
                self.item(&self.rows[*row])?
                    .worktree
                    .as_ref()?
                    .path
                    .as_path(),
            )
        })
    }

    pub fn shows_failed_deletion(&self, worktree: &Path) -> bool {
        self.deletion_rows_in_view().any(|path| path == worktree)
    }

    /// The rows folded under `fold` that selecting it selects: those whose
    /// worktree is being deleted are dealt with.
    fn pickable(&self, fold: Fold) -> impl Iterator<Item = &CardRef> {
        (self.listing.folded(fold).iter())
            .map(move |row| &self.rows[*row])
            .filter(move |row| !self.deletes_worktree(row))
            .map(|row| &row.card)
    }

    /// Where `command` leads from a row, or `None` where its work has no such
    /// place, or is losing it. A worktree isn't deleted from under its agent.
    fn row_effect(&self, row: &Row, command: &RowCommand) -> Option<work_ui::Effect> {
        if matches!(
            command,
            RowCommand::OpenWorktree
                | RowCommand::OpenEditor(_)
                | RowCommand::Reveal
                | RowCommand::CopyPath
                | RowCommand::DeleteWorktree
        ) && self.deletes_worktree(row)
        {
            return None;
        }
        if *command == RowCommand::DeleteWorktree && row.worked_on {
            return None;
        }
        command.effect(self.item(row)?)
    }

    fn deletes_worktree(&self, row: &Row) -> bool {
        self.deletion(row) == Some(&RowDeletion::Deleting)
    }

    /// Takes the steward queue as it is now, or `None` where the daemon has
    /// none, which hides all there is of it here.
    pub fn set_steward(&mut self, queue: steward_ui::Shared) {
        self.steward = queue;
        self.find_stewarded();
    }

    /// Finds each row's work in the steward queue.
    fn find_stewarded(&mut self) {
        self.stewarded = match &self.steward {
            Some(queue) if !queue.entries.is_empty() => {
                let entries = steward_ui::Lookup::new(queue);
                self.rows
                    .iter()
                    .filter_map(|row| {
                        let item = ItemRef::of(self.item(row)?);
                        Some((row.card.clone(), entries.find(&item)?))
                    })
                    .collect()
            }
            _ => HashMap::new(),
        };
    }

    /// The branches and pull requests there are to go through, whose last
    /// looks a read of the list brings along.
    pub fn items(&self) -> Vec<ItemRef> {
        self.rows
            .iter()
            .filter(|row| row.is_work())
            .filter_map(|row| Some(look_name(row, self.item(row)?)))
            .collect()
    }

    /// Finds the rows that changed since the person last opened them, and
    /// owes a read where the board has work not yet asked about.
    fn find_unread(&mut self) {
        let mut unread = HashSet::new();
        let mut unasked = false;
        for row in self.rows.iter().filter(|row| row.is_work()) {
            let item = self.item(row).map(|item| (item, look_name(row, item)));
            if let (Some(looks), Some((_, item))) = (&self.looks, &item) {
                unasked |= !looks.contains_key(item);
            }
            // Until it has a pull request, what was filed is read on a page
            // of its own.
            let filed = self.filed_page(row);
            let is_unread = match (filed, item) {
                (Some(candidate), _) => Seen::of(candidate) != Seen::Current,
                (None, Some((item, name))) => self.looked(row, item, &name) == Some(false),
                (None, None) => false,
            };
            if is_unread {
                unread.insert(row.card.clone());
            }
        }
        self.unread = unread;
        self.settle_comments();
        // Once is enough: where that read fails, the next is on schedule.
        if unasked && !self.unasked {
            self.list.owe(Instant::now());
        }
        self.unasked = unasked;
    }

    /// What was filed from a row's work, while opening the row opens its page.
    fn filed_page(&self, row: &Row) -> Option<&Candidate> {
        self.candidates
            .get(row.filed?)
            .filter(|candidate| !row.pull_request && rows::is_open(&candidate.state))
    }

    /// Whether the person's last look at `item` showed what opening its row
    /// would now, or `None` while that isn't known. A pull request's page
    /// shows what was pushed, and a worktree its uncommitted changes too.
    fn looked(&self, row: &Row, item: &crate::work::Item, name: &ItemRef) -> Option<bool> {
        let Some(look) = self.looks.as_ref()?.get(name)? else {
            return Some(false);
        };
        // The page of a pull request can show a commit the board has not
        // heard of yet.
        if row.pull_request
            && let Some(read) = item.pull_request.as_ref().and_then(|shown| shown.read)
            && read.at_unix_ms <= look.at_unix_ms
        {
            return Some(true);
        }
        let same_commit = look
            .head
            .as_deref()
            .zip(shown_commit(row, item))
            .is_none_or(|(seen, now)| seen == now);
        let changed_since =
            !row.pull_request && last_edited(item).is_some_and(|at| at > look.at_unix_ms);
        Some(same_commit && !changed_since)
    }

    /// The selected rows that are unread.
    fn selected_unread(&self) -> impl Iterator<Item = &Row> {
        self.selected_rows()
            .into_iter()
            .filter(move |row| self.unread.contains(&row.card))
    }

    /// The look that sees all the list knows of a row's work. What changed
    /// after the list last heard of it stays unseen.
    fn as_listed(&self, row: &Row, item: &crate::work::Item) -> (ItemRef, Look) {
        let read_at = if row.pull_request {
            item.pull_request
                .as_ref()
                .and_then(|shown| shown.read)
                .map(|read| read.at_unix_ms)
        } else {
            let projects = self.board.iter().flat_map(|board| &board.projects);
            projects
                .filter(|project| project.repository == item.project)
                .find_map(|project| project.scanned_at_unix_ms)
                // A file can be dated later than the scan that found it.
                .max(last_edited(item))
        };
        let name = look_name(row, item);
        // The daemon keeps the later of two looks. The list can hear of a
        // commit in a scan that began before the last one.
        let after = (self.looks.as_ref())
            .and_then(|looks| looks.get(&name)?.as_ref())
            .map_or(0, |known| known.at_unix_ms.saturating_add(1));
        let look = Look {
            at_unix_ms: read_at.unwrap_or(self.now_ms).max(after),
            head: shown_commit(row, item).map(str::to_owned),
        };
        (name, look)
    }

    /// Takes the daemon's account of the person's looks, or keeps the last
    /// one where it couldn't be read. A look the daemon was only just told of
    /// may not be in it yet, unless it refused one.
    fn take_looks(&mut self, listed: Option<Looks>) {
        let Some(mut listed) = listed else {
            return;
        };
        self.unasked = false;
        if !std::mem::take(&mut self.look_refused)
            && let Some(known) = &mut self.looks
        {
            for (item, look) in &mut listed {
                if let Some(Some(known)) = known.remove(item)
                    && look
                        .as_ref()
                        .is_none_or(|look| look.at_unix_ms < known.at_unix_ms)
                {
                    *look = Some(known);
                }
            }
        }
        self.looks = Some(listed);
    }

    /// Shows `read` as read at once. The daemon's own account of it follows.
    pub fn take_read(&mut self, read: &Read) {
        self.take_look(read);
        self.find_unread();
    }

    fn take_look(&mut self, read: &Read) {
        if let Some(looks) = &mut self.looks {
            // As the daemon does, it keeps the later of two looks: a pull
            // request can open on an older one than was marked as read.
            for (item, look) in &read.items {
                let known = looks.entry(item.clone()).or_default();
                if (known.as_ref()).is_none_or(|known| known.at_unix_ms <= look.at_unix_ms) {
                    *known = Some(look.clone());
                }
            }
        }
        for (id, through_ms) in &read.filed {
            if let Some(candidate) = self.candidates.iter_mut().find(|filed| filed.id == *id) {
                candidate.last_viewed_ms = candidate.last_viewed_ms.max(Some(*through_ms));
            }
        }
    }

    /// Lets go of the rows that were marked as read. Those that weren't stay
    /// selected, so that the same button tries them again.
    fn marked_read(
        &mut self,
        rows: &[CardRef],
        result: Result<Vec<(CardRef, String)>, String>,
    ) -> Vec<Effect> {
        let refused = result.unwrap_or_else(|error| {
            let all = rows.iter().cloned();
            all.map(|row| (row, error.clone())).collect()
        });
        let kept: HashSet<_> = refused.iter().map(|(row, _)| row).collect();
        for row in rows.iter().filter(|row| !kept.contains(row)) {
            self.selection.remove(row);
        }
        let Some((first, _)) = refused.first() else {
            return Vec::new();
        };
        let title = self.rows.iter().find(|row| row.card == *first);
        let text = match (refused.len(), title) {
            (1, Some(row)) => format!("“{}” couldn’t be marked as read.", row.title),
            (some, _) if some < rows.len() => format!(
                "{some} of the {} selected couldn’t be marked as read.",
                rows.len()
            ),
            _ => "The selected work couldn’t be marked as read.".to_owned(),
        };
        let mut reasons: Vec<&str> = Vec::new();
        for (_, reason) in &refused {
            let reason = design::failure_cause(reason);
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        let details = Some(reasons.join("\n"));
        self.look_refused = true;
        let mut effects = self.update(Action::Refresh);
        effects.push(Effect::Notice {
            text,
            details,
            warning: true,
        });
        effects
    }

    /// Shows the pull request at this address as read, as it opens on GitHub,
    /// where nothing tells which commit the person saw.
    pub fn opened_on_github(&mut self, url: &str) -> Option<Read> {
        let (row, item) = self.rows.iter().find_map(|row| {
            let item = self.item(row)?;
            let shown = item.pull_request.as_ref()?;
            (row.pull_request && shown.url == url).then_some((row, item))
        })?;
        // Read here already, perhaps at a commit the list has yet to hear of.
        if self.looks.is_some() && !self.unread.contains(&row.card) {
            return None;
        }
        let read = Read {
            items: vec![self.as_listed(row, item)],
            filed: Vec::new(),
        };
        self.take_read(&read);
        Some(read)
    }

    /// The branch or pull request a row is, while the board has it.
    fn item(&self, row: &Row) -> Option<&crate::work::Item> {
        self.board.as_ref()?.items.get(row.item?)
    }

    /// The steward queue's entry of this work, if it is there.
    fn stewarded(&self, card: &CardRef) -> Option<&steward::Entry> {
        self.steward
            .as_ref()?
            .entries
            .get(*self.stewarded.get(card)?)
    }

    /// What came of the pull request of `row`'s work, which `entry` is about.
    fn landing(&self, row: &Row, entry: &steward::Entry) -> Option<steward_ui::Landing> {
        steward_ui::landing(entry, self.item(row)?, &self.board.as_ref()?.projects)
    }

    /// The selected rows the steward queue can take.
    fn stewardable(&self) -> impl Iterator<Item = &crate::work::Item> {
        self.selected_rows()
            .into_iter()
            .filter_map(move |row| self.item_to_steward(row))
    }

    /// The same rows, and what the queue calls their work.
    fn selected_to_steward(&self) -> (Vec<CardRef>, Vec<ItemRef>) {
        self.selected_rows()
            .into_iter()
            .filter_map(|row| {
                let item = self.item_to_steward(row)?;
                Some((row.card.clone(), ItemRef::of(item)))
            })
            .unzip()
    }

    /// The selected rows `command`, which a menu or a row offered, changes the
    /// queue for.
    fn selected_in(&self, command: &steward_ui::Command) -> Vec<CardRef> {
        use steward::Request;
        let steward_ui::Command::Ask(request) = command else {
            return Vec::new();
        };
        let (rows, items) = self.selected_to_steward();
        let concerns = |item: &ItemRef| match request {
            Request::Mark { items, .. } => items.contains(item),
            Request::Remove { ids } => (self.steward.as_deref())
                .and_then(|queue| queue.of(item))
                .is_some_and(|entry| ids.contains(&entry.id)),
            Request::Read | Request::Move { .. } => false,
        };
        rows.into_iter()
            .zip(items)
            .filter(|(_, item)| concerns(item))
            .map(|(row, _)| row)
            .collect()
    }

    /// The steward queue changed as `request` asked and is now `queue`: the
    /// `rows` that was about leave the selection, so that what is done next
    /// isn't done to them again. One the queue doesn't have as it was asked,
    /// such as one a run already works on in the other mode, stays selected,
    /// and its row says how it stands.
    pub fn steward_answered(
        &mut self,
        rows: &[CardRef],
        request: &steward::Request,
        queue: &steward::Queue,
    ) {
        let kept: HashSet<&CardRef> = match request {
            steward::Request::Mark { items, mode } => self
                .rows
                .iter()
                .filter(|row| {
                    self.item(row).map(ItemRef::of).is_some_and(|item| {
                        items.iter().any(|asked| steward::same_work(asked, &item))
                            && !queue.of(&item).is_some_and(|entry| {
                                entry.mode == *mode && entry.finished_at_unix_ms.is_none()
                            })
                    })
                })
                .map(|row| &row.card)
                .collect(),
            // An agent that took one meanwhile keeps it.
            steward::Request::Remove { ids } => self
                .rows
                .iter()
                .filter(|row| {
                    self.item(row)
                        .and_then(|item| queue.of(&ItemRef::of(item)))
                        .is_some_and(|entry| ids.contains(&entry.id))
                })
                .map(|row| &row.card)
                .collect(),
            steward::Request::Read | steward::Request::Move { .. } => HashSet::new(),
        };
        let done: Vec<_> = (rows.iter())
            .filter(|row| !kept.contains(row))
            .cloned()
            .collect();
        self.let_go(&done);
    }

    /// Takes rows out of the selection, as what it was made for is done.
    fn let_go(&mut self, rows: &[CardRef]) {
        for row in rows {
            self.selection.remove(row);
        }
    }

    /// The branch or pull request a row is, where the steward queue can take
    /// it: one that isn't work any more has it refuse all it is marked with,
    /// and one the person dismissed is only listed for the agent there.
    fn item_to_steward(&self, row: &Row) -> Option<&crate::work::Item> {
        if !row.is_work() {
            return None;
        }
        let projects = &self.board.as_ref()?.projects;
        self.item(row).filter(|item| {
            projects
                .iter()
                .any(|project| project.repository == item.project && item.is_candidate(project))
        })
    }

    /// What the key that stewards a row does now: mark it, or take it off
    /// the queue where it waits. Nothing once an agent has it.
    fn steward_toggle(&self, row: &Row) -> Option<steward_ui::Command> {
        let item = ItemRef::of(self.item_to_steward(row)?);
        steward_ui::toggle(self.steward.as_deref()?, &[item])
    }

    /// What the menu of `item`'s row offers for the steward queue: opened on
    /// one of several selected, it is about them all.
    fn steward_choices(
        &self,
        queue: &steward::Queue,
        item: &crate::work::Item,
        selected: bool,
    ) -> Vec<steward_ui::Choice> {
        if selected {
            let all: Vec<_> = self.stewardable().map(ItemRef::of).collect();
            if all.len() > 1 {
                return steward_ui::choices_for_all(queue, &all);
            }
        }
        steward_ui::choices(queue, &ItemRef::of(item))
    }

    /// What keeps the agents on `row` from finishing, by their chats: those in
    /// its worktree, and the one that filed it unless it has gone on to other
    /// work, as the board no longer lists it once it exits. Nothing while an
    /// agent there goes on, or waits for the person: the row says that instead.
    fn halts(&self, row: &Row) -> HashMap<TerminalId, &Halt> {
        let agents = row
            .item
            .and_then(|item| self.board.as_ref()?.items.get(item))
            .into_iter()
            .flat_map(|item| &item.sessions)
            .filter(|session| session.is_agent());
        if agents.clone().any(|session| self.goes_on(session)) {
            return HashMap::new();
        }
        let filed_by = row
            .filed
            .and_then(|filed| self.candidates.get(filed))
            .filter(|candidate| candidate.state != CandidateState::Discarded)
            .and_then(|candidate| self.halted_author(candidate));
        agents
            .map(|session| session.id)
            .chain(filed_by)
            .filter_map(|chat| Some((chat, self.halts.get(&chat)?)))
            .collect()
    }

    /// The pull requests that wait for the person's review in the projects
    /// shown.
    fn reviews(&self) -> impl Iterator<Item = &Review> {
        let shown = self.filter.project.as_ref();
        (self.facts.reviews.iter())
            .filter(move |review| shown.is_none_or(|project| *project == review.project))
    }

    /// Whether the agent of `session` is at work or waits for the person,
    /// whatever stopped it before.
    fn goes_on(&self, session: &crate::work::Session) -> bool {
        session.waits_on_user()
            || match self.halts.get(&session.id) {
                // Its provider can still call this work.
                Some(Halt::OutOfUsage { .. }) => false,
                // It is being tried again, which the daemon says next.
                Some(Halt::Stopped(_)) => matches!(
                    session.state,
                    ActivityState::Working | ActivityState::Background
                ),
                None => session.is_live(),
            }
    }

    /// The chat of the agent that filed `candidate`, where that has stopped
    /// and this is the work it was last on. The agent can have gone on in
    /// another session since it filed this.
    fn halted_author(&self, candidate: &Candidate) -> Option<TerminalId> {
        if self.halts.is_empty() {
            return None;
        }
        let author = candidate.author.as_ref()?;
        // The sessions it is known to have had.
        let chats: Vec<TerminalId> = std::iter::once(author.session)
            .chain(
                self.sessions
                    .iter()
                    .filter(|session| session.lineage == author.lineage.0)
                    .map(|session| session.id),
            )
            .collect();
        let (&chat, halt) = self
            .halts
            .iter()
            .filter(|(chat, _)| chats.contains(chat))
            // Of two that tell the same, the session it went on in.
            .max_by_key(|(chat, halt)| (halt.stopped_at(), **chat != author.session, **chat))?;
        let listed = self.work_of(&chats);
        let goes_on = listed
            .iter()
            .flat_map(|item| &item.sessions)
            .any(|session| chats.contains(&session.id) && self.goes_on(session));
        (!goes_on && self.last_worked_in(&chats, &listed, halt) == Some(&candidate.worktree))
            .then_some(chat)
    }

    /// The work the board lists any of `chats` on, in its order.
    fn work_of(&self, chats: &[TerminalId]) -> Vec<&crate::work::Item> {
        let mut places: Vec<usize> = chats
            .iter()
            .filter_map(|chat| self.places.chats.get(chat))
            .flatten()
            .copied()
            .collect();
        places.sort_unstable();
        places.dedup();
        places
            .into_iter()
            .filter_map(|at| self.board.as_ref()?.items.get(at))
            .collect()
    }

    /// The worktree the agent that had `chats`, which the board has on
    /// `listed`, last filed or changed work in before `halt`. The board lists a
    /// chat where it started, which alone doesn't say that it worked there.
    fn last_worked_in<'a>(
        &'a self,
        chats: &[TerminalId],
        listed: &[&'a crate::work::Item],
        halt: &Halt,
    ) -> Option<&'a PathBuf> {
        let until = match halt {
            // The time of one cut off can be from before its last changes.
            Halt::Stopped(fact) if fact.kind != CUT_OFF => fact.at_ms,
            Halt::Stopped(_) | Halt::OutOfUsage { .. } => None,
        };
        let changed = |item: &crate::work::Item| {
            let others = item
                .sessions
                .iter()
                .any(|session| session.is_agent() && !chats.contains(&session.id));
            if others {
                // Theirs, for all that is known.
                return None;
            }
            let own_commits = item
                .comparison
                .as_ref()
                .is_some_and(|comparison| comparison.ahead > 0);
            let committed = item
                .head
                .as_ref()
                .filter(|_| own_commits)
                .and_then(|head| head.committed_at_unix_ms);
            let written = item
                .dirty
                .as_ref()
                .and_then(|dirty| dirty.newest_modified_at_unix_ms);
            [committed, written]
                .into_iter()
                .flatten()
                .filter(|at| until.is_none_or(|until| *at <= until))
                .max()
        };
        let filed = self
            .candidates
            .iter()
            .filter(|candidate| {
                candidate
                    .author
                    .as_ref()
                    .is_some_and(|author| chats.contains(&author.session))
            })
            .map(|candidate| {
                let changed = self
                    .places
                    .worktrees
                    .get(&candidate.worktree)
                    .and_then(|at| self.board.as_ref()?.items.get(*at))
                    .and_then(changed);
                (changed.max(Some(candidate.created_ms)), &candidate.worktree)
            });
        // Agents file work of other worktrees from the main checkout, so
        // being there says nothing.
        let listed = listed.iter().filter_map(|item| {
            let tree = item.worktree.as_ref().filter(|tree| !tree.primary)?;
            Some((changed(item), &tree.path))
        });
        listed
            .chain(filed)
            .max_by_key(|(at, _)| *at)
            .map(|(_, worktree)| worktree)
    }

    /// The one of [`Self::halts`] that `row` tells of: the latest to stop,
    /// and a usage limit only where none did.
    fn halt(&self, row: &Row) -> Option<(TerminalId, &Halt)> {
        self.halts(row)
            .into_iter()
            .max_by_key(|(chat, halt)| (halt.stopped_at(), *chat))
    }

    /// The agent on `row` that needs the person: one that waits for them, or
    /// that stopped.
    fn chat_to_help(&self, row: &Row) -> Option<TerminalId> {
        self.item(row)
            .and_then(rows::agent_to_help)
            .map(|session| session.id)
            .or_else(|| self.halt(row).map(|(chat, _)| chat))
    }

    /// Every chat that stopped on each selected row that has one, so that a
    /// row marked as done doesn't go on to tell of another.
    fn selected_stopped(&self) -> Vec<(&Row, Vec<TerminalId>)> {
        self.selected_rows()
            .into_iter()
            .map(|row| {
                let stopped = self
                    .halts(row)
                    .into_iter()
                    .filter(|(_, halt)| matches!(halt, Halt::Stopped(_)))
                    .map(|(chat, _)| chat)
                    .collect::<Vec<_>>();
                (row, stopped)
            })
            .filter(|(_, stopped)| !stopped.is_empty())
            .collect()
    }

    pub fn facts(&self) -> &Facts {
        &self.facts
    }

    /// Takes the branches and pull requests there are now.
    pub fn show_board(&mut self, board: Option<&Arc<Board>>) {
        if self.board.as_ref().map(Arc::as_ptr) == board.map(Arc::as_ptr) {
            return;
        }
        let held = self.holds(Instant::now());
        // The daemon sends the board again whenever it has read the projects,
        // mostly to say when that was, which no row shows.
        let same = (self.board.as_deref().zip(board.map(Arc::as_ref)))
            .is_some_and(|(was, now)| rows::same_work(was, now));
        self.board = board.cloned();
        self.places = board.map(|board| Places::of(board)).unwrap_or_default();
        // Rows held in place are due to be sorted once nothing holds them.
        if !same || (self.held && !held) {
            self.reread(held);
        }
    }

    /// What the view needs read when it is shown: what was filed, and the
    /// open page's candidate. Someone who comes back to it finds the latest
    /// work first, unless they left a selection among the rows or are reading
    /// what they opened from one.
    pub fn shown_again(&mut self) -> Vec<Effect> {
        self.now_ms = now_ms();
        // One that is there says so once it moves.
        self.pointed = false;
        if self.selection.is_empty() && !self.reads_on(Instant::now()) {
            self.filter.pull_requests = self.kind_to_list();
            self.arrange(None);
        }
        self.read_again()
    }

    fn read_again(&mut self) -> Vec<Effect> {
        let mut effects: Vec<Effect> = self.read().into_iter().collect();
        if let Some(page) = &mut self.page {
            effects.extend(page.refresh().into_iter().map(Effect::Page));
        }
        effects
    }

    /// A read of what was filed, unless one is in flight.
    fn read(&mut self) -> Option<Effect> {
        let ticket = self.list.start()?;
        // New work on the board moves no revision of what was filed, nor does
        // a look the daemon refused.
        let known = self.list.revision(Instant::now()).copied();
        let known = known.filter(|_| !self.unasked && !self.look_refused);
        Some(Effect::List(ticket, known))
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

    pub fn update(&mut self, action: Action) -> Vec<Effect> {
        self.now_ms = now_ms();
        if !action.is_reply()
            && !matches!(action, Action::Refresh | Action::Tick | Action::Pointed(_))
        {
            // Anything else the person does settles the rows being swept.
            if !matches!(
                action,
                Action::Extend(_) | Action::CheckTo(_) | Action::CheckEnd
            ) {
                self.selection.end_sweep();
            }
        }
        match action {
            Action::CopyComment(id) => self
                .outbox
                .unsent()
                .find(|comment| comment.id == id)
                .map(|comment| Effect::Copy(comment.text.clone()))
                .into_iter()
                .collect(),
            Action::DiscardComment(id) => {
                self.forget_comment(id);
                Vec::new()
            }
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
                self.chosen_kind = None;
                self.filter.pull_requests = self.kind_to_list();
                self.relist();
                Vec::new()
            }
            Action::PullRequests(filter) => {
                self.choose_kind(filter);
                self.kind = filter;
                vec![Effect::SavePullRequestFilter(filter)]
            }
            Action::WorkedOn(only) => {
                self.filter.worked_on = only;
                self.relist();
                Vec::new()
            }
            Action::ShowElsewhere => {
                let Some((place, _)) = self.elsewhere() else {
                    return Vec::new();
                };
                // Looking further for the kind listed stays on it here, and
                // the settings keep theirs, which may be another.
                let same_kind = place.pull_requests == self.filter.pull_requests;
                self.filter.project = place.project;
                self.filter.worked_on = place.worked_on;
                self.choose_kind(place.pull_requests);
                self.relist();
                // The button that had the keyboard went with what it said.
                let mut effects = self.resume();
                if self.kind != place.pull_requests && !same_kind {
                    self.kind = place.pull_requests;
                    effects.push(Effect::SavePullRequestFilter(self.kind));
                }
                effects
            }
            Action::ReviewsMenu(open) => self.toggle(REVIEWS_CONTROL_ID, open),
            Action::OpenReview(review) => {
                self.menu = None;
                vec![Effect::Board(work_ui::Effect::OpenPullRequest {
                    project: review.project,
                    number: review.number,
                    url: review.url,
                })]
            }
            Action::Fold(fold, open) => {
                self.unfolded.insert(fold, open);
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
            Action::Pointed(pointed) => {
                self.pointed = pointed;
                Vec::new()
            }
            Action::Refresh => {
                // A read in flight may predate what this is to show.
                self.list.owe(Instant::now());
                self.read_again()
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
                    // Without the looks it is asked for whole again.
                    if listed.looks.is_some() || self.looks.is_none() {
                        self.list.set_revision(listed.revision, now);
                    }
                    self.candidates = listed.candidates;
                    self.summaries = listed.summaries;
                    self.sessions = listed.sessions;
                    self.take_looks(listed.looks);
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
                Some((_, Line::Project(_))) | None => Vec::new(),
            },
            Action::ToggleCurrent => match self.current() {
                Some((line, Line::Row(row))) => {
                    self.selection.toggle(&self.rows[row].card);
                    self.go_to(line)
                }
                Some((_, Line::Fold(Fold::Finished))) => {
                    self.update(Action::CheckFold(Fold::Finished))
                }
                Some((_, Line::Fold(fold))) => self.update(Action::Fold(fold, !self.unfolds(fold))),
                Some((_, Line::Project(_))) | None => Vec::new(),
            },
            Action::ToggleRow(card) => {
                self.cursor = Some(Cursor::Card(card));
                self.update(Action::ToggleCurrent)
            }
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
            Action::CheckProject(project) => {
                let listed = self
                    .listing
                    .groups
                    .iter()
                    .filter(|group| group.project == project)
                    .flat_map(|group| &group.rows);
                self.selection
                    .toggle_all(listed.map(|row| &self.rows[*row].card));
                Vec::new()
            }
            Action::CheckFold(fold) => {
                // Only what is listed is ever acted on.
                self.unfolded.insert(fold, true);
                self.set_lines();
                let picked: Vec<_> = self.pickable(fold).cloned().collect();
                self.selection.toggle_all(picked.iter());
                self.cursor = Some(Cursor::Fold(fold));
                self.left_on().into_iter().collect()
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
            Action::DeleteSelected => {
                self.menu = None;
                let clearable: Vec<_> = self.clearable().collect();
                if clearable.is_empty() {
                    return Vec::new();
                }
                vec![Effect::ConfirmDelete(clearable)]
            }
            Action::OnRow(card, command) => (self.rows.iter())
                .find(|row| row.card == card)
                .and_then(|row| self.row_effect(row, &command))
                .map(Effect::Board)
                .into_iter()
                .collect(),
            Action::OpenChat(chat) => vec![Effect::OpenChat(chat)],
            Action::SettleSelected => {
                let (rows, stopped): (Vec<_>, Vec<_>) = self
                    .selected_stopped()
                    .into_iter()
                    .map(|(row, stopped)| (row.card.clone(), stopped))
                    .unzip();
                if rows.is_empty() {
                    return Vec::new();
                }
                // The window shows them as done at once.
                let mut effects = vec![Effect::Settle(stopped.concat())];
                effects.extend(self.left_on());
                self.let_go(&rows);
                effects
            }
            Action::ReadSelected => {
                let rows: Vec<_> = self
                    .selected_unread()
                    .filter_map(|row| {
                        let mut read = Read::default();
                        match (self.filed_page(row), self.item(row)) {
                            (Some(filed), _) => read.filed.push((filed.id, filed.updated_ms)),
                            (None, Some(item)) => read.items.push(self.as_listed(row, item)),
                            (None, None) => return None,
                        }
                        Some((row.card.clone(), read))
                    })
                    .collect();
                if rows.is_empty() {
                    return Vec::new();
                }
                for (_, read) in &rows {
                    self.take_look(read);
                }
                self.find_unread();
                // Its button goes, and the keyboard with it.
                let mut effects = vec![Effect::MarkRead(rows)];
                effects.extend(self.left_on());
                effects
            }
            Action::MarkedRead(rows, result) => self.marked_read(&rows, result),
            Action::LookKept(Ok(())) => Vec::new(),
            // The work opened all the same. Its title goes back to bold.
            Action::LookKept(Err(_)) => {
                self.look_refused = true;
                self.update(Action::Refresh)
            }
            Action::StewardSelected(mode) => {
                let (rows, items) = self.selected_to_steward();
                if self.steward.is_none() || items.is_empty() {
                    return Vec::new();
                }
                let command = steward_ui::Command::Ask(steward::Request::Mark { items, mode });
                // The bar goes once the queue has them, and the keyboard with
                // it.
                let mut effects = vec![Effect::Steward(command, rows)];
                effects.extend(self.left_on());
                effects
            }
            Action::Steward(command) => {
                let rows = self.selected_in(&command);
                vec![Effect::Steward(command, rows)]
            }
            Action::ToggleSteward => {
                let (command, rows) = if self.selection.is_empty() {
                    let command = match self.current() {
                        Some((_, Line::Row(row))) => self.steward_toggle(&self.rows[row]),
                        _ => None,
                    };
                    (command, Vec::new())
                } else {
                    // Those that already are as the key leaves the others are
                    // done with too, so that it doesn't undo them next.
                    let (rows, items) = self.selected_to_steward();
                    let command = (self.steward.as_deref())
                        .and_then(|queue| steward_ui::toggle(queue, &items));
                    (command, rows)
                };
                (command.map(|command| Effect::Steward(command, rows)))
                    .into_iter()
                    .collect()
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
                    let holds = |fold: &Fold| {
                        let mut folded = self.listing.folded(*fold).iter();
                        !self.unfolds(*fold) && folded.any(|row| self.rows[*row].card == card)
                    };
                    let folded = Fold::ALL.into_iter().find(holds);
                    self.cursor = Some(Cursor::Card(card));
                    if let Some(fold) = folded {
                        self.unfolded.insert(fold, true);
                        self.set_lines();
                    }
                }
                self.resume()
            }
            Action::Answer(visit, action) => {
                // Feedback sent from a page since left and opened again is
                // still on its way there, and a completed mutation of the
                // candidate still shown belongs on it too.
                let same_visit = self.page_visit() == Some(visit);
                let same_page = self.page.as_ref().is_some_and(|page| match &action {
                    page::Action::Sent(id, _) => page.awaits(*id),
                    page::Action::Discarded(_, Ok(candidate))
                    | page::Action::ChannelReady(Ok(candidate)) => page.id() == candidate.id,
                    _ => false,
                });
                if same_visit || same_page {
                    let mut effects = self.update(Action::Page(action));
                    // Leaving the page that asked cancels auto-opening its
                    // channel even if the same candidate was opened again.
                    if !same_visit {
                        effects.retain(|effect| {
                            !matches!(effect, Effect::Page(page::Effect::OpenChannel(_)))
                        });
                    }
                    return effects;
                }
                // The page that asked is gone. Keep the list current with any
                // change the daemon completed, and still carry out what the
                // person asked to happen beyond the page: deleting a
                // dismissed candidate's worktree, or saying that a change
                // failed. Do not open a channel once the page was left, so a
                // late reply never pulls the person from where they moved.
                match action {
                    page::Action::Discarded(delete_worktree, Ok(candidate)) => {
                        let held = self.holds(Instant::now());
                        let worktree = (delete_worktree && !candidate.worktree_gone)
                            .then(|| candidate.worktree.clone());
                        self.selection.remove(&rows::card(&candidate));
                        self.replace(*candidate);
                        self.reread(held);
                        self.list.cancel();
                        let mut effects: Vec<Effect> = worktree
                            .map(|path| Effect::Page(page::Effect::DeleteWorktree(path)))
                            .into_iter()
                            .collect();
                        effects.extend(self.read());
                        effects
                    }
                    page::Action::Discarded(_, Err(error)) => vec![Effect::Notice {
                        text: "The candidate couldn’t be dismissed.".to_owned(),
                        details: Some(design::failure_cause(&error).to_owned()),
                        warning: true,
                    }],
                    page::Action::ChannelReady(Ok(candidate)) => {
                        let held = self.holds(Instant::now());
                        self.replace(*candidate);
                        self.reread(held);
                        self.list.cancel();
                        self.read().into_iter().collect()
                    }
                    page::Action::ChannelReady(Err(error)) => vec![Effect::Notice {
                        text: "The channel couldn’t be opened.".to_owned(),
                        details: Some(design::failure_cause(&error).to_owned()),
                        warning: true,
                    }],
                    page::Action::Sent(id, result) => {
                        self.settle_unsent(id, result).into_iter().collect()
                    }
                    page::Action::StewardFailed { what, error } => vec![Effect::Notice {
                        text: what.to_owned(),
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
                let discarded = match &action {
                    page::Action::Discarded(_, Ok(candidate)) => Some(rows::card(candidate)),
                    _ => None,
                };
                let mutated = matches!(
                    &action,
                    page::Action::Discarded(_, Ok(_)) | page::Action::ChannelReady(Ok(_))
                );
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
                let held = self.holds(Instant::now());
                if let Some(card) = discarded {
                    self.selection.remove(&card);
                }
                if let Some(candidate) = newer {
                    if candidate.state == CandidateState::Discarded {
                        self.selection.remove(&rows::card(&candidate));
                    }
                    self.replace(candidate);
                    self.reread(held);
                }
                let mut effects: Vec<Effect> = effects.into_iter().map(Effect::Page).collect();
                if mutated {
                    self.list.cancel();
                    effects.extend(self.read());
                }
                effects
            }
            Action::Work(action) => vec![Effect::Work(action)],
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

    /// Why the window can't go yet: feedback is on its way. What isn't sent
    /// is saved with the window ([`Self::unsent_feedback`]).
    pub fn close_blocker(&self) -> Option<&'static str> {
        if self.outbox.is_sending() {
            return Some("Wait for your comment on a pull request to be sent.");
        }
        let sending = self.page.as_ref().is_some_and(Page::is_sending)
            || self.unsent.values().any(page::Unsent::is_sending);
        sending.then_some("Wait for your feedback on a candidate to be sent.")
    }

    /// Why a window that won't come back can't go yet: what it saves would
    /// go with it.
    pub fn unsent_blocker(&self) -> Option<&'static str> {
        match self.unsent_feedback().len() {
            0 => self.outbox.has_unsent().then_some(
                "Your comment on a pull request didn’t arrive, or may not have. Look at it in Candidates or discard it.",
            ),
            1 => Some("Your feedback on a candidate isn’t sent. Send it or discard it."),
            _ => Some("Your feedback on several candidates isn’t sent. Send it or discard it all."),
        }
    }

    /// The candidates with feedback the person wrote and has not sent, the
    /// one shown first.
    pub fn unsent_candidates(&self) -> impl Iterator<Item = CandidateId> + '_ {
        self.page
            .as_ref()
            .filter(|page| page.unsent().is_some())
            .map(Page::id)
            .into_iter()
            .chain(self.unsent.keys().copied())
    }

    /// Drops the feedback written on every candidate and not sent, unless
    /// some is on its way.
    pub fn discard_unsent(&mut self) -> bool {
        if self.close_blocker().is_some() {
            return false;
        }
        self.unsent.clear();
        self.outbox.discard_unsent();
        if let Some(page) = &mut self.page {
            page.discard_unsent();
        }
        true
    }

    /// What the person wrote on each candidate and has not sent, for the
    /// window to save.
    pub fn unsent_feedback(&self) -> BTreeMap<CandidateId, UnsentFeedback> {
        let left = self
            .unsent
            .iter()
            .map(|(candidate, unsent)| (*candidate, unsent.saved()));
        let shown = self
            .page
            .as_ref()
            .and_then(|page| Some((page.id(), page.unsent()?.saved())));
        left.chain(shown).collect()
    }

    /// The view of a window that comes back with this feedback not sent.
    pub fn with_unsent_feedback(feedback: BTreeMap<CandidateId, UnsentFeedback>) -> Self {
        Self {
            unsent: feedback
                .into_iter()
                .map(|(candidate, unsent)| (candidate, unsent.into()))
                .collect(),
            ..Self::default()
        }
    }

    /// Takes the answer to feedback whose page was left. What was sent is no
    /// longer kept as unsent; what wasn't stays, to be sent again from the
    /// page, and the person hears that it didn't arrive.
    fn settle_unsent(
        &mut self,
        id: uuid::Uuid,
        result: Result<FeedbackReceipt, String>,
    ) -> Option<Effect> {
        let trouble = match &result {
            Err(error) => Some((
                "Your feedback may not have arrived. Open the candidate to see whether it did.",
                design::failure_cause(error).to_owned(),
            )),
            Ok(receipt) => match &receipt.delivery {
                FeedbackDelivery::Failed(reason)
                | FeedbackDelivery::FailedToStart { reason, .. } => {
                    Some(("Your feedback was saved but not delivered.", reason.clone()))
                }
                _ => None,
            },
        };
        let candidate = self
            .unsent
            .iter()
            .find(|(_, unsent)| unsent.awaits(id))
            .map(|(candidate, _)| *candidate);
        if let Some(candidate) = candidate
            && let Some(unsent) = self.unsent.remove(&candidate)
        {
            // The page settles it as it would have, had it stayed open.
            let mut page = Page::new(candidate, None, Vec::new());
            page.restore(unsent);
            page.update(page::Action::Sent(id, result), false);
            if let Some(unsent) = page.take_unsent() {
                self.unsent.insert(candidate, unsent);
            }
        }
        trouble.map(|(text, details)| Effect::Notice {
            text: text.to_owned(),
            details: Some(details),
            warning: true,
        })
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
        self.pointed = false;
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

    /// The branch or pull request a candidate was filed from, likewise.
    fn filed_item(&self, id: CandidateId) -> Option<&crate::work::Item> {
        let filed = self.candidates.iter().position(|filed| filed.id == id)?;
        self.item(self.rows.iter().find(|row| row.filed == Some(filed))?)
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
    /// board, and what was filed or that it can't be read. Drawn sooner, its
    /// rows would move as the rest arrived.
    pub fn ready(&self) -> bool {
        self.board.is_some() && (self.list.loaded() || self.list.error().is_some())
    }

    /// Whether the rows hold their places as the work changes: while one could
    /// move from under the pointer, some are selected, or one opened from here
    /// is read. Else what an agent is at now would stand last. The keyboard is
    /// on a row, and moves with it.
    fn holds(&self, now: Instant) -> bool {
        self.ready() && (self.pointed || !self.selection.is_empty() || self.reads_on(now))
    }

    /// Whether a pull request opened from here is still being read.
    fn reads_on(&self, now: Instant) -> bool {
        self.reading
            .is_some_and(|at| now.saturating_duration_since(at) < READING)
    }

    /// Works the rows out again from the board and what was filed. With
    /// `held`, those listed stay where they are.
    fn reread(&mut self, held: bool) {
        let standing = held.then(|| self.listing.standing(&self.rows));
        let was_at = self.cursor_line();
        self.rows = self
            .board
            .as_ref()
            .map(|board| rows::rows(board, &self.candidates, &self.summaries))
            .unwrap_or_default();
        if !self.selection.is_empty() {
            self.selection
                .retain(&self.rows.iter().map(|row| &row.card).collect());
        }
        // Another kind would take away every row there is to press.
        if !self.listed || self.lines.is_empty() {
            self.filter.pull_requests = self.kind_to_list();
        }
        self.listed = self.ready();
        self.arrange(standing);
        self.find_stewarded();
        self.find_unread();
        // The keyboard stays where it was when its row leaves the board: on
        // what took its place, or on the last row.
        if self.cursor.is_some() && self.cursor_line().is_none() {
            self.cursor = was_at
                .and_then(|line| {
                    self.stops()
                        .find(|stop| *stop >= line)
                        .or_else(|| self.stops().last())
                })
                .and_then(|line| self.cursor_at(line));
        }
    }

    /// Lists the rows afresh, in answer to someone who asked for others.
    fn relist(&mut self) {
        // Rows folded away for being all there was show again when they are
        // for another filter.
        self.unfolded.retain(|_, unfolded| *unfolded);
        self.arrange(None);
        if self.cursor_line().is_none() {
            self.cursor = None;
        }
    }

    /// Puts the rows the filter lets through in order, around those of
    /// `standing`.
    fn arrange(&mut self, standing: Option<Standing>) {
        self.held = standing.is_some();
        self.listing = self
            .board
            .as_ref()
            .map(|board| Listing::of(&self.rows, board, &self.filter, standing.as_ref()))
            .unwrap_or_default();
        self.counts = Counts::of(&self.rows, &self.filter, &self.listing);
        self.figures = Figures::of(&self.rows, &self.listing);
        self.several_projects = self.listing.several_projects(&self.rows);
        self.set_lines();
    }

    fn unfolds(&self, fold: Fold) -> bool {
        let nothing_else = || {
            self.listing.groups.is_empty()
                && match fold {
                    Fold::Old => self.filter.narrows(),
                    // Those are listed for whoever looks for one.
                    Fold::Finished => {
                        self.listing.folded(Fold::Old).is_empty()
                            && !self.filter.query.trim().is_empty()
                    }
                }
        };
        (self.unfolded.get(&fold).copied()).unwrap_or_else(nothing_else)
    }

    fn set_lines(&mut self) {
        self.lines = rows::lines(&self.listing, |fold| self.unfolds(fold));
        self.keys = self
            .lines
            .iter()
            .map(|line| match line {
                Line::Project(group) => heading_key(&self.listing.groups[*group].project),
                Line::Row(row) => self.rows[*row].widget_key(),
                Line::Fold(fold) => fold_key(*fold),
            })
            .collect();
        self.shown = self
            .lines
            .iter()
            .filter_map(|line| match line {
                Line::Row(row) => Some(self.rows[*row].card.clone()),
                Line::Project(_) | Line::Fold(_) => None,
            })
            .collect();
    }

    /// The lines the keyboard stops on: all but the projects' names.
    fn stops(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.lines.len()).filter(|line| self.is_stop(*line))
    }

    fn is_stop(&self, line: usize) -> bool {
        !matches!(self.lines[line], Line::Project(_))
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
            (Line::Fold(fold), Cursor::Fold(on)) => fold == on,
            _ => false,
        })
    }

    fn cursor_at(&self, line: usize) -> Option<Cursor> {
        match self.lines[line] {
            Line::Row(row) => Some(Cursor::Card(self.rows[row].card.clone())),
            Line::Fold(fold) => Some(Cursor::Fold(fold)),
            Line::Project(_) => None,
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

    /// The row or line that takes the keyboard when the list is given it, once
    /// there is one to give it to.
    pub fn keyboard_focus(&self) -> Option<widget::Id> {
        let (line, _) = self.current()?;
        self.cursor_at(line).map(|cursor| cursor.control())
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
        if let Cursor::Card(card) = &cursor {
            self.selection.anchor_at(card);
        }
        let control = cursor.control();
        self.cursor = Some(cursor);
        vec![Effect::Reveal(control)]
    }

    fn step(&mut self, step: ListStep) -> Vec<Effect> {
        if self.page.is_some() || !self.ready() {
            return Vec::new();
        }
        let next = match self.cursor_line() {
            // The first key finds the first row, but for End.
            None if step != ListStep::Last => self.first_stop(),
            at => step.target(
                at,
                self.lines.len(),
                Ends::Stop,
                |line| self.is_stop(line),
                |from, to| self.show_at_once(from, to),
            ),
        };
        next.map_or_else(Vec::new, |line| self.go_to(line))
    }

    /// Whether the lines `from` to `to` show at once.
    fn show_at_once(&self, from: usize, to: usize) -> bool {
        let (_, view) = self.scroll.get();
        list::height_of(&self.lines[from..=to]) <= view
    }

    /// Shift with a key that steps: every row from the one the keyboard was on
    /// when Shift went down to the one it reaches joins the selection, and
    /// going back lets go of those it leaves.
    fn extend(&mut self, step: ListStep) -> Vec<Effect> {
        if self.selection.sweeping_from().is_none()
            && let (Some(_), Some(Cursor::Card(card))) = (self.cursor_line(), &self.cursor)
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

    /// The last row the keyboard has swept: the one it is on, or on the line
    /// that folds rows away, the row it passed to get there.
    fn swept_to(&self) -> Option<&CardRef> {
        let to = self.cursor_line()?;
        let row = |line: &Line| match line {
            Line::Row(row) => Some(&self.rows[*row].card),
            Line::Project(_) | Line::Fold(_) => None,
        };
        let from_below = self.selection.sweeping_from().is_some_and(|from| {
            self.lines[to..]
                .iter()
                .filter_map(row)
                .any(|card| card == from)
        });
        if from_below {
            self.lines[to..].iter().find_map(row)
        } else {
            self.lines[..=to].iter().rev().find_map(row)
        }
    }

    /// Opens a row's work, leaving the keyboard on the row. A pull request's
    /// page and that of filed work say themselves what they showed, once they
    /// have. Where an agent has changed nothing yet, its chat is all there is
    /// to show.
    fn open(&mut self, card: CardRef) -> Vec<Effect> {
        self.menu = None;
        self.selection.anchor_at(&card);
        self.cursor = Some(Cursor::Card(card.clone()));
        let agent = (self.rows.iter())
            .find(|row| row.card == card)
            .and_then(|row| Some((row, self.item(row)?)))
            .filter(|(row, item)| row.only_agent || rows::has_nothing_to_read(item))
            .and_then(|(_, item)| rows::agent_to_open(item));
        if let Some(agent) = agent {
            return vec![Effect::OpenChat(agent.id)];
        }
        let opened = self.opened(&card);
        let mut effects = vec![Effect::Show(card)];
        effects.extend(opened.map(Effect::Opened));
        effects
    }

    /// Shows a branch as read, as its changes or its worktree open. Nothing
    /// opens where it has neither.
    pub fn opened(&mut self, card: &CardRef) -> Option<Read> {
        let row = (self.rows.iter()).find(|row| row.card == *card && !row.pull_request)?;
        let item = self.item(row)?;
        if self.filed_page(row).is_some()
            || (item.worktree.is_none() && self.branch_of(row).is_none())
        {
            return None;
        }
        let (name, mut look) = self.as_listed(row, item);
        // It opens as it is now, not as it was listed.
        look.at_unix_ms = look.at_unix_ms.max(self.now_ms);
        let read = Read {
            items: vec![(name, look)],
            filed: Vec::new(),
        };
        self.take_read(&read);
        Some(read)
    }

    /// The branch a row opens on what it changes, and what that is compared
    /// with. A pull request and what was filed have pages of their own, and
    /// only a window on this computer can ask Git.
    fn branch_of(&self, row: &Row) -> Option<(&crate::work::Item, &str)> {
        if !self.local || row.pull_request || self.filed_page(row).is_some() {
            return None;
        }
        let item = self.item(row).filter(|item| item.branch.is_some())?;
        let compared = item.comparison.as_ref().map(|compared| &compared.base);
        let base = compared.or_else(|| {
            let projects = &self.board.as_ref()?.projects;
            let project = (projects.iter()).find(|project| project.repository == item.project)?;
            project.base.as_ref()
        })?;
        Some((item, base.as_str()))
    }

    fn describe_branch(&self, card: &CardRef, visit: u64) -> Option<Candidate> {
        let row = self.rows.iter().find(|row| row.card == *card)?;
        let (item, base) = self.branch_of(row)?;
        branch::describe(row, item, base, visit)
    }

    /// Opens what a row's branch changes, where it has no other page.
    pub fn open_branch(&mut self, card: &CardRef) -> Option<(BranchPage, Vec<page::Effect>)> {
        let visit = self.branch_visit.wrapping_add(1);
        let described = self.describe_branch(card, visit)?;
        self.branch_visit = visit;
        Some(BranchPage::open(card.clone(), described, visit, self.theme))
    }

    /// Reads an open branch again when that is due.
    pub fn freshen_branch(&self, branch: &mut BranchPage) -> Vec<page::Effect> {
        let described = self.describe_branch(branch.card(), branch.visit());
        branch.freshen(described)
    }

    /// The next row after `card`, or before it, that opens on what its branch
    /// changes, in the list as it is filtered now.
    pub fn branch_beside(&self, card: &CardRef, forward: bool) -> Option<CardRef> {
        let is_shown =
            |line: &Line| matches!(line, Line::Row(row) if self.rows[*row].card == *card);
        self.lines_beside(is_shown, forward)
            .into_iter()
            .find_map(|line| {
                let Line::Row(row) = line else { return None };
                let row = &self.rows[row];
                self.branch_of(row).map(|_| row.card.clone())
            })
    }

    /// Whether the old rows are folded away with such branches among them.
    pub fn folds_branches(&self) -> bool {
        let mut old = self.listing.folded(Fold::Old).iter();
        !self.unfolds(Fold::Old) && old.any(|row| self.branch_of(&self.rows[*row]).is_some())
    }

    /// The lines after the one that `is_shown`, or before it, nearest first.
    /// Where that has left the list, they are those around where the keyboard
    /// was left.
    fn lines_beside(&self, is_shown: impl Fn(&Line) -> bool, forward: bool) -> Vec<Line> {
        let shown = (self.cursor_line())
            .filter(|line| is_shown(&self.lines[*line]))
            .or_else(|| self.lines.iter().position(&is_shown));
        let (before, after) = match shown {
            Some(line) => (line, line + 1),
            None => {
                let line = self.cursor_line().unwrap_or(0);
                (line, line)
            }
        };
        if forward {
            self.lines[after..].to_vec()
        } else {
            self.lines[..before].iter().rev().copied().collect()
        }
    }

    /// The open pull requests after `project`'s `number` in the list as it is
    /// filtered now, or before it, nearest first. Where that one has left the
    /// list, as by merging, they are those around where the keyboard was left.
    pub fn pull_requests_beside(
        &self,
        project: &Path,
        number: u64,
        forward: bool,
    ) -> Vec<(CardRef, u64)> {
        let pull_request = |line: &Line| {
            let Line::Row(row) = line else { return None };
            let row = &self.rows[*row];
            let open = self.item(row)?.pull_request.as_ref()?;
            row.pull_request.then(|| (row.card.clone(), open.number))
        };
        // A branch checked out twice has a row for each checkout.
        let is_shown = |(card, listed): &(CardRef, u64)| {
            *listed == number && card.project.as_path() == project
        };
        let shows = |line: &Line| pull_request(line).is_some_and(|row| is_shown(&row));
        self.lines_beside(shows, forward)
            .iter()
            .filter_map(pull_request)
            .filter(|row| !is_shown(row))
            .collect()
    }

    /// Whether the old rows are folded away with pull requests among them.
    pub fn folds_pull_requests(&self) -> bool {
        let mut old = self.listing.folded(Fold::Old).iter();
        !self.unfolds(Fold::Old) && old.any(|row| self.rows[*row].pull_request)
    }

    /// Has the keyboard go on from a row whose pull request is now read,
    /// while the rows hold their places.
    pub fn go_on_from(&mut self, card: CardRef) {
        self.reading = Some(Instant::now());
        self.selection.anchor_at(&card);
        self.cursor = Some(Cursor::Card(card));
    }

    /// No pull request opened from here is read any more.
    pub fn done_reading(&mut self) {
        self.reading = None;
    }

    /// Leaves the keyboard on the row a press just acted on, so that no key
    /// goes to another that had it. Where the keyboard was on none, or on one
    /// no longer listed, it is on the first.
    fn left_on(&self) -> Option<Effect> {
        self.keyboard_focus().map(Effect::LeaveKeyboardOn)
    }

    /// Selects a row or takes it out, or with Shift held, selects from the
    /// last row toggled or opened, as a file list does. The keyboard carries
    /// on from there.
    fn check(&mut self, card: CardRef) -> Vec<Effect> {
        if self.modifiers.shift() {
            self.selection.extend_to(&card, &self.shown);
        } else {
            self.selection.toggle(&card);
        }
        self.cursor = Some(Cursor::Card(card));
        self.left_on().into_iter().collect()
    }

    /// The agents that feedback can't start a new chat on.
    pub fn set_unusable(&mut self, unusable: Vec<Provider>) {
        self.unusable = unusable;
    }

    /// The keyboard's modifiers, which decide what a click on a row does.
    pub fn set_modifiers(&mut self, modifiers: iced::keyboard::Modifiers) {
        self.modifiers = modifiers;
    }

    /// The selected work an action takes: what is listed, in the list's
    /// order, and never what the filters hide.
    pub fn selected(&self) -> Vec<CardRef> {
        self.selected_rows()
            .into_iter()
            .map(|row| row.card.clone())
            .collect()
    }

    /// The selected rows that are listed, in order. What the filters hide or
    /// the line at the end folds away stays selected, and the bar counts it.
    fn selected_rows(&self) -> Vec<&Row> {
        self.lines
            .iter()
            .filter_map(|line| match line {
                Line::Row(row) => Some(&self.rows[*row]),
                Line::Project(_) | Line::Fold(_) => None,
            })
            .filter(|row| self.selection.contains(&row.card))
            .collect()
    }

    /// The selected branches whose worktrees can be asked about. A pull
    /// request's is still needed until that is merged or closed, that of work
    /// filed for review until it is dismissed, which offers to delete it, and
    /// one with an agent on it while that is there.
    fn clearable(&self) -> impl Iterator<Item = Clearable> + '_ {
        self.selected_rows()
            .into_iter()
            .filter(|row| !row.pull_request && !row.only_agent && !row.worked_on)
            .filter(|row| !self.deletes_worktree(row))
            .filter(|row| self.filed_page(row).is_none())
            .filter_map(|row| Some((row, self.item(row)?)))
            .filter(|(_, item)| rows::has_linked_worktree(item))
            .filter_map(|(row, item)| {
                let worktree = item.worktree.as_ref()?.path.clone();
                Some(Clearable {
                    title: row.title.clone(),
                    detail: format!(
                        "{} · {}",
                        self.facts.project_name(&row.card.project),
                        work_ui::name(item)
                    ),
                    worktree,
                })
            })
    }

    /// The selected work listed that was filed for review and is in a state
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
        let text = if refused.is_empty() {
            format!("Dismissed {}", candidates(done))
        } else {
            format!("Dismissed {done} of {}", candidates(total))
        };
        let warning = !refused.is_empty();
        // One reason is enough to act on; a whole list of them would bury
        // the notice, and the refused rows stay selected to look at. Its
        // sentence joins the summary, and any report it keeps goes beneath.
        let (refused, details) = if let Some((title, error)) = refused.first() {
            let (reason, report) = design::failure_parts(error);
            let refused = match refused.len() {
                1 => format!("The other stays selected. {title}: {reason}"),
                others => format!(
                    "The rest stay selected. {title}: {}, and {} more",
                    reason.trim_end_matches('.'),
                    others - 1
                ),
            };
            (Some(refused), report.map(str::to_owned))
        } else {
            (None, None)
        };
        let mut effects = vec![if dismissed.is_empty() {
            Effect::Notice {
                text: match refused {
                    Some(refused) => format!("{text}. {refused}"),
                    None => text,
                },
                details,
                warning,
            }
        } else {
            Effect::DeleteWorktrees {
                dismissed,
                text,
                refused,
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
        for row in &self.rows {
            *counts.entry(row.card.project.as_path()).or_default() +=
                usize::from(row.fold.is_none());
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
    /// took the key. The arrows, Page Up and Page Down, Home and End walk the
    /// list, selecting with Shift; Enter opens the row, `c` the chat of its
    /// agent that waits or stopped, `s` marks it for stewarding or takes it
    /// off the queue, Space selects it, Ctrl+A selects every row listed and
    /// Escape clears the selection. On a candidate's page, Escape goes back
    /// and `c` writes feedback.
    pub fn key(&self, event: &iced::keyboard::Event) -> Option<Action> {
        use iced::keyboard::{Event, Key, key::Named};
        let Event::KeyPressed {
            key,
            modifiers,
            physical_key,
            repeat,
            ..
        } = event
        else {
            return None;
        };
        if self.menu.is_some() || (self.page.is_none() && !self.ready()) {
            return None;
        }
        let letter = latin_key(key, *physical_key);
        let key = key.as_ref();
        let command = modifiers.control() || modifiers.logo();
        if self.page.is_none() && command && !modifiers.alt() && !modifiers.shift() {
            return (letter == Some('a') && !self.shown.is_empty()).then_some(Action::SelectAll);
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
                    // Then the comment being written on a line, which is kept.
                    None if page.comment_open() => Some(Action::Page(page::Action::CloseDraft)),
                    None => Some(Action::Back),
                },
                _ if letter == Some('c') => Some(Action::Page(page::Action::FocusComposer)),
                _ => None,
            };
        }
        if let Key::Named(named) = key
            && let Some(step) = ListStep::named(named)
        {
            return Some(if modifiers.shift() {
                Action::Extend(step)
            } else {
                Action::Step(step)
            });
        }
        match key {
            // Held, it selects once rather than flicker.
            Key::Character(" ") if !repeat => Some(Action::ToggleCurrent),
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            _ if letter == Some('c') => match self.current() {
                Some((_, Line::Row(row))) => {
                    self.chat_to_help(&self.rows[row]).map(Action::OpenChat)
                }
                _ => None,
            },
            // Held, it marks once rather than on and off.
            _ if letter == Some('s') && !repeat && self.steward.is_some() => {
                Some(Action::ToggleSteward)
            }
            Key::Named(Named::Escape) if !self.selection.is_empty() => Some(Action::ClearSelection),
            _ => None,
        }
    }

    /// Draws a branch opened from the list.
    pub fn view_branch<'a>(
        &'a self,
        branch: &'a BranchPage,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, page::Action> {
        let mut items = self.board.iter().flat_map(|board| &board.items);
        let item = items.find(|item| branch.card().names(item));
        branch.page().view(page::Context {
            facts: &self.facts,
            unusable: &self.unusable,
            modal_open,
            now_ms: now_ms().max(1),
            local: true,
            daemon_health,
            steward: None,
            projects: &[],
            pull_request: item.and_then(rows::open_number),
        })
    }

    /// Draws the list or the page open over it. `work` is the Work board's
    /// own state, which knows what its cards' facts still hold and what the
    /// daemon could not read.
    pub fn view<'a>(
        &'a self,
        work: &'a work_ui::State,
        folders: Folders<'a>,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        if let Some(page) = &self.page {
            let context = page::Context {
                facts: &self.facts,
                unusable: &self.unusable,
                modal_open,
                now_ms: self.now_ms.max(1),
                local: self.local,
                daemon_health,
                steward: self.steward.as_deref().zip(self.filed_item(page.id())),
                projects: self
                    .board
                    .as_ref()
                    .map_or(&[], |board| board.projects.as_slice()),
                pull_request: None,
            };
            return page.view(context).map(Action::Page);
        }
        list::View {
            state: self,
            work,
            folders,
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

/// The control that folds rows away, likewise.
fn fold_id(fold: Fold) -> widget::Id {
    option_id(match fold {
        Fold::Old => "candidates.old",
        Fold::Finished => "candidates.finished",
    })
}

/// The key that opens the chat of the agent that stopped on the row the
/// keyboard is on, as its button names it.
const CHAT_KEY: &str = "C";

/// The identity of a line that folds rows away among the list's widgets.
const fn fold_key(fold: Fold) -> u64 {
    match fold {
        Fold::Old => 0,
        Fold::Finished => 1,
    }
}

/// The identity of a project's name among the list's widgets.
fn heading_key(project: &Path) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    project.hash(&mut hasher);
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
    author(candidate, sessions).and_then(|session| {
        session
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .or_else(|| session.provider.map(|provider| provider.label().to_owned()))
    })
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

    pub fn pull_request_filter(&self) -> PullRequestFilter {
        self.filter.pull_requests
    }

    /// Whether a read of what was filed is in flight.
    pub fn reading(&self) -> bool {
        self.list.reading()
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
