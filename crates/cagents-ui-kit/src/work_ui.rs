//! The Work pane: the daemon's board of every worktree and branch in
//! progress, as what comes next for each, as columns of cards or as one list
//! newest first, for every project or for one.
//!
//! The daemon owns the board and pushes each changed one; this state only
//! filters and presents it. A pin is shown at once and confirmed by the next
//! board, so a card moves the moment it is moved.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use crate::{
    agent::ActivityState,
    design::{self, space},
    model::{HostSessionProof, TerminalId},
    ui_controls::{
        Calendar, Close, Holds, Icon, icon_button, owned, placeholder, pointer_moves_focus,
        popover, popover_choice, popover_item,
        search_toggle::{Event as SearchEvent, Ids as SearchIds, SearchToggle},
    },
    work::{
        ActivitySource, Board, Column, Forge, Item, ItemKey, PullRequestState,
        holders::{Contributor, Holders, SendBack, SentBack},
    },
};

pub mod next_step;

/// The width of the column of card ages, which fits the longest, `Yesterday`.
const AGE_WIDTH: f32 = 56.0;

/// A semantic color, read from the drawing theme.
pub(crate) type Toned = fn(&Theme) -> iced::Color;

/// The narrowest a board column may be before the board scrolls sideways.
const COLUMN_MIN_WIDTH: f32 = 248.0;
/// A column's width when the board scrolls sideways.
const COLUMN_WIDTH: f32 = 280.0;
const SCOPE_MENU_WIDTH: f32 = 280.0;
const CARD_MENU_WIDTH: f32 = 264.0;
/// The most agents a card's menu lists to focus, most in need first, so a
/// busy card's menu still fits the window.
const MENU_AGENTS: usize = 4;
/// The most sessions the agent mark's tooltip lists.
const MARK_SESSIONS: usize = 6;
/// The details of what the board could not read.
const PROBLEMS_WIDTH: f32 = 440.0;
const PROBLEMS_MAX_HEIGHT: f32 = 360.0;

/// A board card's height before it has been measured: a one-line title, its
/// caption and a line of marks at the compact sizes.
const CARD_ESTIMATE: f32 = 84.0;
/// Around the lane's cards, inside the lane: room for the ring keyboard
/// focus draws around a card.
const CARD_LIST_INSET: f32 = space::XS;
/// A list row's height before it has been measured: title and facts lines.
const ROW_ESTIMATE: f32 = 54.0;

/// The keys a culled column keeps each card's widget state by.
fn card_keys(items: &[&Item]) -> Vec<u64> {
    items
        .iter()
        .map(|item| card_key(&item.project, &item.key))
        .collect()
}

/// A card's key in a culled column, from what identifies it.
fn card_key(project: &std::path::Path, key: &ItemKey) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

/// One card on the board, by what identifies it to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CardRef {
    pub project: PathBuf,
    pub key: ItemKey,
}

impl CardRef {
    pub fn of(item: &Item) -> Self {
        Self {
            project: item.project.clone(),
            key: item.key.clone(),
        }
    }

    pub fn names(&self, item: &Item) -> bool {
        item.project == self.project && item.key == self.key
    }

    /// The key a culled column keeps this card's widget state by.
    pub(crate) fn widget_key(&self) -> u64 {
        card_key(&self.project, &self.key)
    }

    /// One of this card's controls, by `role`, for focus to return to.
    fn control_id(&self, role: &str) -> widget::Id {
        widget::Id::new(format!(
            "work.card.{:016x}.{role}",
            card_key(&self.project, &self.key)
        ))
    }
}

/// The scope picker's control.
pub const SCOPE_CONTROL_ID: &str = "work.scope";
/// The control that opens what the board could not read.
pub const PROBLEMS_CONTROL_ID: &str = "work.problems";
/// The search button the card filter opens from, and returns to.
pub const FILTER_TOGGLE_ID: &str = "work.filter.toggle";
/// The card filter's field, while it is open.
pub const FILTER_ID: &str = "work.filter";
const FILTER: SearchIds = SearchIds {
    button: FILTER_TOGGLE_ID,
    field: FILTER_ID,
};

/// The pane's views; the window remembers the one last chosen.
pub use crate::settings::WorkView as Layout;

/// A revision belongs to one daemon incarnation.
#[derive(Debug, Clone)]
pub struct BoardVersion {
    pub daemon: Arc<HostSessionProof>,
    pub revision: u64,
}

impl BoardVersion {
    fn supersedes(&self, old: &Self) -> bool {
        self.daemon != old.daemon || self.revision > old.revision
    }
}

/// What the board subscription reports.
#[derive(Debug, Clone)]
pub enum Watch {
    /// A board, and whether it is the first of its connection, whose
    /// revisions start where that daemon's do.
    Board {
        version: BoardVersion,
        board: Arc<Board>,
        first: bool,
    },
    /// What became of the problems of the board's pull requests, all of them.
    SentBack(Vec<SentBack>),
    /// Which session holds each of the board's cards, with what became of the
    /// problems of its pull requests: what [`Layout::NextStep`] reads in place
    /// of [`Watch::SentBack`].
    Holders(Holders),
    /// The subscription failed and is being retried.
    Lost(String),
}

/// The destination on the rendered row, which can change under the same card key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Worktree(PathBuf),
    PullRequest { number: u64, url: String },
}

fn worktree_destination(item: &Item) -> Option<Destination> {
    Some(Destination::Worktree(item.worktree.as_ref()?.path.clone()))
}

fn pr_destination(item: &Item) -> Option<Destination> {
    let pr = item.pull_request.as_ref()?;
    Some(Destination::PullRequest {
        number: pr.number,
        url: pr.url.clone(),
    })
}

fn primary_destination(item: &Item) -> Option<Destination> {
    worktree_destination(item).or_else(|| pr_destination(item))
}

#[derive(Debug, Clone)]
pub struct PinTicket {
    pane: u64,
    card: CardRef,
    operation: uuid::Uuid,
}

#[derive(Debug)]
struct Pin {
    pane: u64,
    operation: uuid::Uuid,
    /// What the daemon is currently being asked to save.
    submitted: Option<Column>,
    /// The latest placement chosen by the user.
    desired: Option<Column>,
    /// A later click can choose the same column again after another choice.
    queued: bool,
    /// Wait for a board after a successful reply to reconcile with the daemon.
    accepted: Option<BoardVersion>,
}

#[derive(Debug, Clone)]
pub enum Action {
    Watched(u64, Watch),
    Rendered(u64, Box<Action>),
    /// The clock moved: relative times are redrawn.
    Tick,
    /// Reconnects the board watch immediately after a failure.
    Retry,
    ScopeMenu(bool),
    /// Opens or closes the details of what the board could not read.
    Problems(bool),
    /// Escape or a Close control closed the open popover: focus goes back
    /// to the control that opened it.
    Dismiss(widget::Id),
    /// Shows one project, by repository, or all of them.
    Scope(Option<PathBuf>),
    /// The card filter; [`SearchEvent::Open`] is also Find in pane.
    Filter(SearchEvent),
    /// Shows the view chosen in the switch, which Work opens on from then on.
    Layout(Layout),
    /// Shows a view that something else in the window leads to, such as its
    /// own command. Work still opens on the one last chosen.
    Visit(Layout),
    /// What a row of [`Layout::NextStep`] does.
    Next(next_step::Action),
    /// The card's main action: its worktree, else its pull request.
    Open(CardRef, Option<Destination>),
    /// Opens a card's actions from its actions control, or closes them.
    Menu(CardRef, bool),
    /// Opens a card's actions from a right click on the card itself.
    CardMenu(CardRef),
    OpenDestination(CardRef, Destination),
    OpenUrl(CardRef, String),
    /// Chooses a folder to open as a project, where none is open.
    OpenFolder,
    FocusSession(CardRef, TerminalId),
    /// Drafts a chat about the card's pull request, of this number, whose
    /// agent the person closed.
    StartAgent(CardRef, u64),
    Copy(CardRef, String),
    /// Pins a card to a column, or unpins it with `None`.
    Pin(CardRef, Option<Column>),
    Pinned(PinTicket, Result<BoardVersion, String>),
}

impl Action {
    /// Whether the action arrives without the user doing anything, so it
    /// must not count as interaction with the window.
    pub fn background(&self) -> bool {
        matches!(self, Self::Watched(..) | Self::Tick | Self::Pinned(..))
    }
}

/// What only the application can do for this pane.
#[derive(Debug, Clone)]
pub enum Effect {
    /// Put the keyboard on this control.
    Focus(widget::Id),
    /// Hand the keyboard back to this control, which opened a popover just
    /// dismissed, as [`crate::ui_controls::return_focus`] does.
    ReturnFocus(widget::Id),
    Pin {
        ticket: PinTicket,
        project: PathBuf,
        item: ItemKey,
        column: Option<Column>,
    },
    OpenWorktree {
        project: PathBuf,
        path: PathBuf,
    },
    OpenPullRequest {
        project: PathBuf,
        number: u64,
        url: String,
    },
    OpenUrl(String),
    OpenFolder,
    FocusSession(TerminalId),
    /// Draft a chat about pull request `number`, in its worktree if it has
    /// one, for the person to send.
    StartAgent {
        project: PathBuf,
        number: u64,
        worktree: Option<PathBuf>,
    },
    Copy(String),
    /// Ask the person about merging the pull request at `url`, shown to them
    /// at the commit `head`.
    Merge {
        url: String,
        head: String,
    },
    /// Open Work on this view from now on.
    Remember(Layout),
}

#[derive(Debug, Default)]
pub struct State {
    pane: u64,
    /// Monotonic generation for the active board-watch subscription: bumped on
    /// `reset()`, `Retry`, daemon return while disconnected, and computer wake
    /// so stale watch messages from dropped threads are ignored without
    /// retiring rendered controls or in-flight pins.
    watch_generation: u64,
    /// Whether the window does not offer candidates, so the pane neither
    /// shows them nor switches to them.
    hides_candidates: bool,
    /// The board shown: the daemon's, with the pins not yet confirmed.
    board: Option<Arc<Board>>,
    /// The newest the window has seen of each pull request, which the cards
    /// show.
    pull_requests: Arc<crate::pull_request_observations::Observations>,
    /// What became of the problems of each project's pull requests, by
    /// number.
    sent_back: HashMap<PathBuf, HashMap<u64, SendBack>>,
    /// Which session holds each card, while [`Layout::NextStep`] shows and
    /// the daemon has said.
    holders: Option<HashMap<CardRef, Contributor>>,
    next: next_step::Prepared,
    /// The daemon's last board, which a refused pin reverts to.
    confirmed: Option<Arc<Board>>,
    /// Each card's searchable text, lowercase, in board order.
    search: Vec<String>,
    /// The cards in the order shown, as indexes into the board's: the
    /// daemon's newest-activity-first order as of the last sort, which
    /// [`settled_order`] keeps until cards come or go or a minute passes.
    order: Vec<usize>,
    /// The board time the cards were last sorted at.
    sorted_at_unix_ms: Option<u64>,
    version: Option<BoardVersion>,
    /// Why the subscription is down, while it is retried.
    lost: Option<String>,
    /// True while a user-initiated or reconnect watch attempt is in flight
    /// after a loss, so Try again shows "Trying again…" until it answers.
    retrying: bool,
    /// True while the current watch subscription has delivered a live board
    /// and has not detached (focus loss, occlusion, sleep, or layout switch).
    /// Used so a live idle push stream dropping timestamps `last_read_ms` at
    /// disconnect, whereas a failed connect after being hidden or asleep keeps
    /// the older `last_read_ms`.
    watch_live: bool,
    /// Local wall-clock timestamp (Unix ms) of the last live board state, for
    /// stale-age wording when disconnected (kept purely on the local clock so
    /// remote daemon clock skew never freezes the stale age).
    last_read_ms: Option<u64>,
    /// Local wall-clock timestamp (Unix ms) refreshed on board events and
    /// `Tick`, paired with `last_read_ms` for stale-age formatting.
    local_now_ms: u64,
    scope: Option<PathBuf>,
    scope_menu: bool,
    /// Whether the details of what the board could not read are open.
    problems_open: bool,
    filter: SearchToggle,
    layout: Layout,
    menu: Option<CardRef>,
    /// Whether the card's menu opened from a right click on the card,
    /// rather than from its actions control.
    menu_from_card: bool,
    pins: HashMap<CardRef, Pin>,
    /// The last pin that failed.
    error: Option<String>,
    now_unix_ms: u64,
    /// The moment the pull requests' states were last held to (see
    /// [`State::hold_pull_requests`]), and when time alone next changes
    /// which of them still show, while the board is the one it was worked
    /// out for.
    held_at: u64,
    lapses_at: Option<Option<u64>>,
    /// Project repository path -> `Forge::Synced.at_unix_ms`, indexed once
    /// when the board changes for O(1) fallback lookup on legacy cards that
    /// carry no per-PR [`crate::work::Read`].
    project_synced: HashMap<PathBuf, u64>,
    /// Card identity -> original board evidence timestamp (Unix ms) before
    /// cross-surface lifecycle overlay, keeping checks and review badges tied
    /// to each card's own read without merging across distinct cards/projects.
    card_evidence_at: HashMap<CardRef, u64>,
    /// Where this window shows each session, which names an untitled one.
    places: HashMap<TerminalId, SessionPlace>,
}

/// Where a window shows a session: the channel it is open in, and its
/// pane's position among the channel's panes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPlace {
    pub channel: Arc<str>,
    pub position: usize,
}

impl State {
    /// The control `card`'s menu returns the keyboard to when dismissed:
    /// the card a right click opened it on, or the card's actions control.
    fn menu_opener(&self, card: &CardRef) -> widget::Id {
        card.control_id(if self.menu_from_card && self.menu.as_ref() == Some(card) {
            "open"
        } else {
            "actions"
        })
    }

    /// Forgets the board when the pane closes, so a reopened pane never
    /// shows a board from before it was closed.
    pub fn reset(&mut self) {
        let scope = self.scope.take();
        let (layout, hides_candidates) = (self.layout, self.hides_candidates);
        let mut pins = std::mem::take(&mut self.pins);
        // Closing the pane retires its presentation. A sent write still
        // owns its card's transport lane until its reply arrives.
        pins.retain(|_, pin| pin.accepted.is_none());
        let pull_requests = std::mem::take(&mut self.pull_requests);
        *self = Self {
            pull_requests,
            pins,
            pane: self.pane + 1,
            watch_generation: self.watch_generation.wrapping_add(1),
            scope,
            layout,
            hides_candidates,
            ..Self::default()
        };
    }

    pub fn pane(&self) -> u64 {
        self.pane
    }

    /// The active watch subscription's generation, used as the subscription's
    /// identity and to fence incoming [`Action::Watched`] updates.
    pub fn watch_generation(&self) -> u64 {
        self.watch_generation
    }

    /// Clears transient live/retrying state when the board watch detaches
    /// (e.g., focus loss, occlusion, or switching away from the board layout).
    pub fn watch_detached(&mut self) {
        self.retrying = false;
        self.watch_live = false;
    }

    /// Replaces the active board watch immediately (bumping its subscription
    /// generation so any sleeping backoff or sleep-stalled socket is torn down
    /// and a fresh watch starts at once).
    pub fn reconnect(&mut self) {
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.retrying = self.lost.is_some();
        self.watch_live = false;
    }

    /// Reconnects immediately if the board watch is currently disconnected.
    pub fn reconnect_if_lost(&mut self) {
        if self.lost.is_some() {
            self.reconnect();
        }
    }

    /// Reconnects immediately if the last confirmed board came from a
    /// different daemon incarnation than `bound`.
    pub fn reconnect_if_daemon_changed(&mut self, bound: Option<&HostSessionProof>) {
        let daemon_changed = matches!(
            (&self.version, bound),
            (Some(version), Some(bound)) if version.daemon.as_ref() != bound
        );
        if daemon_changed {
            self.reconnect();
        }
    }

    /// The board shown.
    pub fn board(&self) -> Option<&Arc<Board>> {
        self.board.as_ref()
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Whether the pane shows the project checkouts rather than the board.
    pub fn shows_worktrees(&self) -> bool {
        self.layout == Layout::Worktrees
    }

    /// Whether the window offers candidates, which the pane switches to.
    pub fn offers_candidates(&self) -> bool {
        !self.hides_candidates
    }

    /// Offers candidates or not. A pane showing them when they are withdrawn
    /// is the caller's to move to another layout.
    pub fn offer_candidates(&mut self, offered: bool) {
        self.hides_candidates = !offered;
    }

    /// Whether the pane shows the candidates rather than the board.
    pub fn shows_candidates(&self) -> bool {
        self.layout == Layout::Candidates
    }

    /// Whether the pane shows the agents.
    pub fn shows_agents(&self) -> bool {
        self.layout == Layout::Agents
    }

    /// Whether the pane shows what comes next for each piece of work.
    pub fn shows_next_step(&self) -> bool {
        self.layout == Layout::NextStep
    }

    /// Shows `layout`, or what comes next in place of candidates the window
    /// no longer offers.
    pub fn show(&mut self, layout: Layout) {
        self.layout = match layout {
            Layout::Candidates if self.hides_candidates => Layout::default(),
            layout => layout,
        };
        self.menu = None;
        self.scope_menu = false;
        self.problems_open = false;
        if self.layout != Layout::NextStep {
            // Who holds what is asked for only while it shows, so what was
            // said before goes out of date.
            self.holders = None;
        }
        self.left_board();
        self.prepare_next();
    }

    /// An empty filter left open loses its field when another view replaces
    /// the board, and with it the blur that would fold it, so fold it here.
    fn left_board(&mut self) {
        if !self.layout.is_board() {
            self.filter.fold();
        }
        if !self.layout.reads_board() {
            self.watch_detached();
        }
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Rendered(pane, action) if pane == self.pane && self.layout.is_board() => {
                self.update(*action)
            }
            Action::Watched(
                generation,
                Watch::Board {
                    version,
                    board,
                    first,
                },
            ) if generation == self.watch_generation => {
                // A board pushed while the subscription was answered can
                // arrive before the answer; the newer one stands.
                if self
                    .version
                    .as_ref()
                    .is_none_or(|old| version.supersedes(old))
                {
                    self.pins.retain(|_, pin| {
                        pin.accepted
                            .as_ref()
                            .is_none_or(|through| !version.supersedes(through))
                    });
                    self.version = Some(version);
                    self.now_unix_ms = board.generated_at_unix_ms.max(now_unix_ms());
                    let local_now = crate::live_read::now_ms();
                    self.local_now_ms = local_now;
                    self.last_read_ms = Some(local_now);
                    let (order, sorted_at) = settled_order(
                        self.confirmed
                            .as_deref()
                            .map(|shown| (shown, self.order.as_slice())),
                        self.sorted_at_unix_ms,
                        &board,
                    );
                    self.order = order;
                    self.sorted_at_unix_ms = Some(sorted_at);
                    if self
                        .scope
                        .as_ref()
                        .is_some_and(|scope| !board.projects.iter().any(|p| p.repository == *scope))
                    {
                        // The project closed.
                        self.scope = None;
                    }
                    if self
                        .menu
                        .as_ref()
                        .is_some_and(|card| !board.items.iter().any(|item| card.names(item)))
                    {
                        self.menu = None;
                    }
                    // Details that are no longer offered do not reopen by
                    // themselves when they are again.
                    if self.problems_open && problems(&board, self.scope.as_deref()).is_empty() {
                        self.problems_open = false;
                    }
                    self.confirmed = Some(board);
                    self.lost = None;
                    self.retrying = false;
                    self.watch_live = true;
                } else if first {
                    self.now_unix_ms = board.generated_at_unix_ms.max(now_unix_ms());
                    let local_now = crate::live_read::now_ms();
                    self.local_now_ms = local_now;
                    self.last_read_ms = Some(local_now);
                    self.lost = None;
                    self.retrying = false;
                    self.watch_live = true;
                }
                // An older board's reads of pull requests still count.
                self.apply_pins();
                None
            }
            Action::Watched(generation, Watch::SentBack(sent))
                if generation == self.watch_generation =>
            {
                self.take_sent_back(sent);
                self.prepare_next();
                None
            }
            Action::Watched(generation, Watch::Holders(holders))
                if generation == self.watch_generation && self.shows_next_step() =>
            {
                self.take_sent_back(holders.sent_back);
                self.holders = Some(
                    holders
                        .cards
                        .into_iter()
                        .map(|held| {
                            let card = CardRef {
                                project: held.project,
                                key: held.key,
                            };
                            (card, held.holder)
                        })
                        .collect(),
                );
                self.prepare_next();
                None
            }
            Action::Watched(generation, Watch::Lost(error))
                if generation == self.watch_generation =>
            {
                let local_now = crate::live_read::now_ms();
                self.local_now_ms = local_now;
                // A live push stream is current right up until it drops, so
                // mark the disconnect moment only when this watch had actually
                // been live; a failed connect after being hidden or asleep
                // preserves the true older `last_read_ms`.
                if self.watch_live && self.lost.is_none() && self.board.is_some() {
                    self.last_read_ms = Some(local_now);
                }
                self.lost = Some(error);
                self.retrying = false;
                self.watch_live = false;
                None
            }
            Action::Retry => {
                if self.lost.is_some() && !self.retrying {
                    self.reconnect();
                }
                None
            }
            Action::Tick => {
                self.now_unix_ms = now_unix_ms();
                self.local_now_ms = crate::live_read::now_ms();
                self.prepare_next();
                None
            }
            // One popover at a time, however it was opened.
            Action::ScopeMenu(open) => {
                self.scope_menu = open;
                if open {
                    self.menu = None;
                    self.problems_open = false;
                }
                None
            }
            Action::Problems(open) => {
                self.problems_open = open;
                if open {
                    self.menu = None;
                    self.scope_menu = false;
                }
                None
            }
            Action::Dismiss(opener) => {
                if self.scope_menu && opener == widget::Id::new(SCOPE_CONTROL_ID) {
                    self.scope_menu = false;
                } else if self.problems_open && opener == widget::Id::new(PROBLEMS_CONTROL_ID) {
                    self.problems_open = false;
                } else if self
                    .menu
                    .as_ref()
                    .is_some_and(|card| self.menu_opener(card) == opener)
                {
                    self.menu = None;
                } else {
                    return None;
                }
                Some(Effect::ReturnFocus(opener))
            }
            Action::Scope(scope) => {
                if let Some(repository) = &scope
                    && !self.board.as_ref().is_some_and(|board| {
                        board
                            .projects
                            .iter()
                            .any(|project| project.repository == *repository)
                    })
                {
                    return None;
                }
                self.scope = scope;
                self.scope_menu = false;
                self.problems_open = false;
                self.prepare_next();
                None
            }
            Action::Filter(event) => {
                if event == SearchEvent::Open {
                    // As the button is, Find is inert until there are cards
                    // to filter, and the filter takes over from any menu.
                    self.board.as_ref()?;
                    self.menu = None;
                    self.scope_menu = false;
                    self.problems_open = false;
                }
                let effect = self.filter.update(event, FILTER).map(Effect::Focus);
                self.prepare_next();
                effect
            }
            Action::Layout(Layout::Candidates) | Action::Visit(Layout::Candidates)
                if self.hides_candidates =>
            {
                None
            }
            Action::Layout(layout) => {
                self.show(layout);
                Some(Effect::Remember(layout))
            }
            Action::Visit(layout) => {
                self.show(layout);
                None
            }
            Action::Next(action) => self.update_next(action),
            Action::Open(card, destination) => {
                if primary_destination(self.item(&card)?) != destination {
                    return None;
                }
                self.update(Action::OpenDestination(card, destination?))
            }
            Action::Menu(card, open) => {
                if open {
                    self.item(&card)?;
                    self.scope_menu = false;
                    self.problems_open = false;
                    self.menu = Some(card);
                    self.menu_from_card = false;
                } else {
                    self.close_card_menu(&card);
                }
                None
            }
            Action::CardMenu(card) => {
                self.item(&card)?;
                self.update(Action::Menu(card, true));
                self.menu_from_card = true;
                None
            }
            Action::OpenDestination(card, destination) => {
                let item = self.item(&card)?;
                let current = match &destination {
                    Destination::Worktree(_) => worktree_destination(item),
                    Destination::PullRequest { .. } => pr_destination(item),
                };
                if current.as_ref() != Some(&destination) {
                    return None;
                }
                self.close_card_menu(&card);
                match destination {
                    Destination::Worktree(path) => Some(Effect::OpenWorktree {
                        project: card.project,
                        path,
                    }),
                    Destination::PullRequest { number, url } => Some(Effect::OpenPullRequest {
                        project: card.project,
                        number,
                        url,
                    }),
                }
            }
            Action::OpenUrl(card, url) => {
                if self.item(&card)?.linear.as_ref()?.url.as_ref() != Some(&url) {
                    return None;
                }
                self.close_card_menu(&card);
                Some(Effect::OpenUrl(url))
            }
            Action::OpenFolder => Some(Effect::OpenFolder),
            Action::FocusSession(card, id) => {
                if !self
                    .item(&card)?
                    .sessions
                    .iter()
                    .any(|session| session.id == id)
                {
                    return None;
                }
                self.close_card_menu(&card);
                Some(Effect::FocusSession(id))
            }
            Action::StartAgent(card, number) => {
                let item = self.item(&card)?;
                if item.pull_request.as_ref()?.number != number
                    || self.send_back(item) != Some(&SendBack::AgentClosed)
                {
                    return None;
                }
                let worktree = item.worktree.as_ref().map(|worktree| worktree.path.clone());
                self.close_card_menu(&card);
                Some(Effect::StartAgent {
                    project: card.project,
                    number,
                    worktree,
                })
            }
            Action::Copy(card, text) => {
                if copy_branch(self.item(&card)?) != Some(&text) {
                    return None;
                }
                self.close_card_menu(&card);
                Some(Effect::Copy(text))
            }
            Action::Pin(card, column) => {
                self.item(&card)?;
                self.close_card_menu(&card);
                // A new choice supersedes the warning about an earlier one.
                self.error = None;
                let effect = if let Some(pin) = self
                    .pins
                    .get_mut(&card)
                    .filter(|pin| pin.accepted.is_none())
                {
                    // Submit one write per card at a time. Later choices remain
                    // optimistic and coalesce to the last choice.
                    pin.pane = self.pane;
                    pin.desired = column;
                    pin.queued = true;
                    None
                } else {
                    Some(self.submit_pin(card, column))
                };
                self.apply_pins();
                effect
            }
            Action::Pinned(ticket, result) => {
                let card = ticket.card;
                let pin = self
                    .pins
                    .get(&card)
                    .filter(|pin| pin.operation == ticket.operation && pin.accepted.is_none())?;
                if pin.pane != self.pane {
                    self.pins.remove(&card);
                    return None;
                }
                let desired = pin.desired;
                let current = self
                    .confirmed
                    .as_ref()
                    .and_then(|board| board.items.iter().find(|item| card.names(item)));
                let effect = if current.is_some()
                    && (ticket.pane != self.pane
                        || pin.submitted != desired
                        || (pin.queued && result.is_err()))
                {
                    Some(self.submit_pin(card, desired))
                } else {
                    match (current, result) {
                        (Some(_), Ok(through))
                            if self
                                .version
                                .as_ref()
                                .is_none_or(|head| !head.supersedes(&through)) =>
                        {
                            self.pins.get_mut(&card).expect("validated pin").accepted =
                                Some(through);
                        }
                        (Some(_), Err(error)) => {
                            self.pins.remove(&card);
                            self.error = Some(error);
                        }
                        _ => {
                            self.pins.remove(&card);
                        }
                    }
                    None
                };
                self.apply_pins();
                effect
            }
            Action::Rendered(..) | Action::Watched(..) => None,
        }
    }

    fn take_sent_back(&mut self, sent: Vec<SentBack>) {
        self.sent_back.clear();
        for sent in sent {
            self.sent_back
                .entry(sent.project)
                .or_default()
                .insert(sent.number, sent.state);
        }
    }

    fn close_card_menu(&mut self, card: &CardRef) {
        if self.menu.as_ref() == Some(card) {
            self.menu = None;
        }
    }

    fn submit_pin(&mut self, card: CardRef, column: Option<Column>) -> Effect {
        let operation = uuid::Uuid::new_v4();
        self.pins.insert(
            card.clone(),
            Pin {
                pane: self.pane,
                operation,
                submitted: column,
                desired: column,
                queued: false,
                accepted: None,
            },
        );
        Effect::Pin {
            project: card.project.clone(),
            item: card.key.clone(),
            ticket: PinTicket {
                pane: self.pane,
                card,
                operation,
            },
            column,
        }
    }

    /// Records where this window shows each session, so an untitled agent is
    /// named by its channel rather than only by its provider.
    pub fn place_sessions(&mut self, places: HashMap<TerminalId, SessionPlace>) {
        if self.places != places {
            self.places = places;
            self.prepare_next();
        }
    }

    /// Where this window shows `session`, as last recorded.
    pub fn place_of(&self, session: TerminalId) -> Option<&SessionPlace> {
        self.places.get(&session)
    }

    /// Names untitled sessions by provider and channel, omitting a channel
    /// that repeats the card's branch. Number namesakes in pane order and
    /// skip labels already used as session titles.
    fn untitled_session_names<'a>(&'a self, item: &'a Item) -> HashMap<TerminalId, Cow<'a, str>> {
        let titles: HashSet<_> = item
            .sessions
            .iter()
            .filter_map(|session| session.title.as_deref())
            .collect();
        let mut untitled: Vec<_> = item
            .sessions
            .iter()
            .filter(|session| session.title.is_none())
            .map(|session| {
                let place = self.place_of(session.id);
                let channel = place
                    .map(|place| place.channel.as_ref())
                    .filter(|channel| item.branch.as_deref() != Some(*channel));
                let position = place.map_or(usize::MAX, |place| place.position);
                ((session_label(session), channel), position, session.id)
            })
            .collect();
        untitled.sort_unstable();
        let mut labels = HashMap::with_capacity(untitled.len());
        for group in untitled.chunk_by(|left, right| left.0 == right.0) {
            let ((name, channel), _, first) = group[0];
            if group.len() == 1 {
                let label = match channel {
                    Some(channel) => Cow::Owned(format!("{name} in {channel}")),
                    None => Cow::Borrowed(name),
                };
                if !titles.contains(label.as_ref()) {
                    labels.insert(first, label);
                    continue;
                }
            }
            let mut ordinal = 0;
            for &(_, _, id) in group {
                let label = loop {
                    ordinal += 1;
                    let candidate = match channel {
                        Some(channel) => format!("{name} {ordinal} in {channel}"),
                        None => format!("{name} {ordinal}"),
                    };
                    if !titles.contains(candidate.as_str()) {
                        break candidate;
                    }
                };
                labels.insert(id, Cow::Owned(label));
            }
        }
        labels
    }

    /// Shows each card's pull request as the newest read the window has seen.
    pub fn show_pull_requests(
        &mut self,
        seen: &Arc<crate::pull_request_observations::Observations>,
    ) {
        self.take_pull_requests(seen);
        self.apply_pins();
    }

    /// Takes the newest reads of pull requests ahead of the board they came
    /// on: [`Action::Watched`] shows both at once, so a board is worked out
    /// once.
    pub fn take_pull_requests(
        &mut self,
        seen: &Arc<crate::pull_request_observations::Observations>,
    ) {
        self.pull_requests.clone_from(seen);
    }

    /// Holds each card's pull request state to what the board's and window's
    /// credential-scoped reads of GitHub still vouch for at `now`, by the rule
    /// the sidebar and the chat's links follow, and returns when time alone
    /// next changes that.
    pub fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        let moved_backward = now < self.held_at;
        self.held_at = now;
        if !moved_backward
            && let Some(lapses_at) = self.lapses_at
            && lapses_at.is_none_or(|at| at > now)
        {
            return lapses_at;
        }
        let lapses_at = self.board.as_ref().and_then(|board| {
            board
                .items
                .iter()
                .flat_map(|item| {
                    let Some(pr) = item.pull_request.as_ref() else {
                        return [None, None];
                    };
                    let state = crate::sidebar::WorktreePullRequestState::from_work(pr);
                    let card = CardRef::of(item);
                    let (state_at, evidence_at) = self.confirmation_times(&card, item);
                    let state_until = Some(state.holds_until(state_at));
                    let evidence_until = (pr.state == PullRequestState::Open
                        && (pr.checks.is_some() || pr.review.is_some()))
                    .then(|| state.holds_until(evidence_at));
                    [state_until, evidence_until]
                })
                .flatten()
                .filter(|&until| until > now && until != u64::MAX)
                .min()
        });
        self.lapses_at = Some(lapses_at);
        lapses_at
    }

    /// `(state_confirmed_at, evidence_confirmed_at)` for `item`'s pull request.
    ///
    /// A card carrying its own per-PR `Read` is confirmed by that read (not
    /// its project's `Forge::Synced`, which may have reused a cached branch
    /// lookup), extended for lifecycle state by any newer credential-scoped
    /// observation in `self.pull_requests`. A legacy card without `Read` falls
    /// back to the indexed `project_synced` map in O(1).
    fn confirmation_times(&self, card: &CardRef, item: &Item) -> (Option<u64>, Option<u64>) {
        let Some(pr) = item.pull_request.as_ref() else {
            return (None, None);
        };
        let evidence_at = self.card_evidence_at.get(card).copied().or_else(|| {
            pr.read
                .map(|read| read.at_unix_ms)
                .or_else(|| self.project_synced.get(&item.project).copied())
        });
        let state_at = evidence_at.max(self.pull_requests.confirmed_at(pr.read, &pr.url));
        (state_at, evidence_at)
    }

    /// `(state_holds, evidence_holds)` for `item`'s pull request at `self.held_at`.
    pub(crate) fn card_holds(&self, card: &CardRef, item: &Item) -> (Holds, Holds) {
        let (state_at, evidence_at) = self.confirmation_times(card, item);
        (
            Holds::at(self.held_at, state_at),
            Holds::at(self.held_at, evidence_at),
        )
    }

    /// What the board's reads of GitHub still vouch for of `item`'s pull
    /// request state.
    #[cfg(test)]
    fn holds(&self, item: &Item) -> Holds {
        self.card_holds(&CardRef::of(item), item).0
    }

    /// Works out the board shown: the daemon's, as the window last saw its
    /// pull requests, with the pins not yet confirmed.
    fn apply_pins(&mut self) {
        self.overlay_pins();
        self.prepare_next();
    }

    fn overlay_pins(&mut self) {
        self.project_synced.clear();
        self.card_evidence_at.clear();
        if let Some(confirmed) = &self.confirmed {
            for project in &confirmed.projects {
                if let Forge::Synced { at_unix_ms, .. } = project.forge {
                    self.project_synced
                        .insert(project.repository.clone(), at_unix_ms);
                }
            }
            for item in &confirmed.items {
                if let Some(pr) = &item.pull_request
                    && let Some(at) = pr
                        .read
                        .map(|read| read.at_unix_ms)
                        .or_else(|| self.project_synced.get(&item.project).copied())
                {
                    self.card_evidence_at.insert(CardRef::of(item), at);
                }
            }
        }
        self.board = self
            .confirmed
            .as_ref()
            .map(|board| self.pull_requests.show_board(board, self.now_unix_ms));
        self.lapses_at = None;
        if let Some(board) = &self.board {
            self.search = board.items.iter().map(search_text).collect();
        }
        let mut active = self
            .pins
            .iter()
            .filter(|(_, pin)| pin.pane == self.pane)
            .peekable();
        if active.peek().is_none() {
            return;
        }
        let Some(board) = self.board.as_mut().map(Arc::make_mut) else {
            return;
        };
        for (card, pin) in active {
            if let Some(item) = board.items.iter_mut().find(|item| card.names(item)) {
                crate::work::place(item, pin.desired, self.now_unix_ms, board.stale_after_days);
            }
        }
    }

    fn item(&self, card: &CardRef) -> Option<&Item> {
        self.board
            .as_ref()?
            .items
            .iter()
            .find(|item| card.names(item))
    }

    /// The cards in scope that match the query, newest activity first as of
    /// the last sort.
    fn visible(&self) -> impl Iterator<Item = &Item> {
        self.visible_at().map(|(_, item)| item)
    }

    /// [`Self::visible`], each with its place on the board.
    fn visible_at(&self) -> impl Iterator<Item = (usize, &Item)> {
        let query = self.filter.query().trim().to_lowercase();
        self.board
            .iter()
            .flat_map(|board| {
                self.order
                    .iter()
                    .filter_map(|&index| {
                        Some((index, board.items.get(index)?, self.search.get(index)?))
                    })
            })
            .filter(move |(_, item, _)| {
                self.scope
                    .as_ref()
                    .is_none_or(|scope| item.project == *scope)
            })
            .filter(move |(_, _, text)| text.contains(query.as_str()))
            .map(|(index, item, _)| (index, item))
    }

    /// Whether the card filter shows as a field rather than its button:
    /// while the user has it open, and whenever it holds text, so a filter
    /// hiding cards is never out of sight.
    pub fn filter_shown(&self) -> bool {
        self.filter.shown()
    }

    fn retry_control(&self, modal_open: bool) -> crate::live_read::Retry<Action> {
        if self.retrying {
            crate::live_read::Retry::Trying
        } else if modal_open {
            crate::live_read::Retry::Blocked
        } else {
            crate::live_read::Retry::Ready(Action::Retry)
        }
    }

    /// The pane. `shortcuts` name the chord that opens the card filter.
    pub fn view<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        let view: Element<'a, Action> = crate::ui_controls::responsive(move |size| {
            self.layout_view(size.width, modal_open, shortcuts, daemon_health)
        })
        .into();
        let pane = self.pane;
        owned(
            pane,
            view.map(move |action| Action::Rendered(pane, Box::new(action))),
        )
    }

    fn layout_view<'a>(
        &'a self,
        width: f32,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        let header = self.header(modal_open, shortcuts, daemon_health);
        let body = match &self.board {
            None => self.waiting(modal_open, daemon_health),
            Some(board) if board.projects.is_empty() => placeholder("No Git projects are open")
                .icon(Icon::Branch.handle())
                .detail(
                    "Open a Git project and its worktrees, branches and pull requests appear here.",
                )
                .action(crate::ui_controls::open_folder(
                    (!modal_open).then_some(Action::OpenFolder),
                ))
                .into(),
            // Who holds what comes just after the first board. Until then
            // something could look ready that an agent is still on.
            Some(_) if self.shows_next_step() && self.holders.is_none() => {
                self.waiting(modal_open, daemon_health)
            }
            Some(_) => match self.layout {
                Layout::NextStep => self.next_view(width, modal_open),
                Layout::Board => self.board_view(width),
                // The application draws the checkouts in this pane's place.
                Layout::List | Layout::Worktrees | Layout::Candidates | Layout::Agents => {
                    self.list_view()
                }
            },
        };
        widget::column::with_children(vec![header, design::horizontal_rule(), body])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// What stands in for the work while the daemon hasn't sent it: that it
    /// is being read, or why it can't be.
    pub(crate) fn waiting<'a>(
        &'a self,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        match &self.lost {
            Some(error) => crate::live_read::failed(
                if self.layout == Layout::Candidates {
                    "Candidates are unavailable"
                } else {
                    "The Work board is unavailable"
                },
                error,
                self.retry_control(modal_open),
                daemon_health,
            )
            .into(),
            None => reading(),
        }
    }

    fn header<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        let layout = layout_switch(self.layout, !self.hides_candidates);
        // The filter is the toolbar's one flexible element, between the
        // picker and the layout switch.
        let filter = self.filter.view(
            FILTER,
            "Filter cards",
            self.board.is_some(),
            shortcuts,
            Action::Filter,
        );
        let toolbar = crate::ui_controls::pane_toolbar(design::title("Work"))
            .push(self.scope_picker())
            .push_flexible(filter, crate::ui_controls::search_toggle::MIN_WIDTH)
            .push(layout)
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header = widget::column::with_children(vec![toolbar.into()]).spacing(space::XS);
        if let Some(status) = self.status() {
            header = header.push(status);
        }
        if let Some(notice) = self.stale(modal_open, daemon_health) {
            header = header.push(notice);
        }
        widget::container(header)
            .padding(Padding::from([space::S, space::L]))
            .width(Length::Fill)
            .into()
    }

    /// Says that the work shown stopped following the daemon, and since
    /// when. Work that never loaded says why in its place instead.
    pub(crate) fn stale<'a>(
        &'a self,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Option<Element<'a, Action>> {
        self.board.as_ref()?;
        let error = self.lost.as_ref()?;
        Some(crate::live_read::stale_notice(
            if self.layout == Layout::Candidates {
                "the candidates"
            } else {
                "the Work board"
            },
            self.last_read_ms,
            self.local_now_ms,
            error,
            self.retry_control(modal_open),
            daemon_health,
        ))
    }

    /// What the daemon could not read of `scope`, or of every project,
    /// opening the details. `None` when it read everything.
    pub(crate) fn unread(&self, scope: Option<&std::path::Path>) -> Option<Element<'_, Action>> {
        self.problems_view(problems(self.board.as_ref()?, scope))
    }

    /// The scope's name, opening the list of projects with their card counts.
    fn scope_picker(&self) -> Element<'_, Action> {
        let projects = self
            .board
            .as_ref()
            .map(|board| board.projects.as_slice())
            .unwrap_or_default();
        let name = self
            .scope
            .as_ref()
            .and_then(|scope| projects.iter().find(|project| project.repository == *scope))
            .map_or("All projects", |project| project.name.as_str());
        let anchor = widget::button::custom(
            widget::row::with_children(vec![
                design::body(name)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                widget::icon(Icon::ChevronDown.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name("Choose project")
        .id(widget::Id::new(SCOPE_CONTROL_ID))
        .class(crate::ui_controls::control_style(self.scope_menu, None))
        .padding([space::XS, space::S])
        .on_press_maybe((!projects.is_empty()).then_some(Action::ScopeMenu(!self.scope_menu)));
        let anchor = crate::interaction::tooltip(anchor, "Choose project");
        let content = self.scope_menu.then(|| {
            let board = self.board.as_deref();
            let mut counts = HashMap::new();
            for item in board.into_iter().flat_map(|board| &board.items) {
                *counts.entry(&item.project).or_insert(0) += 1;
            }
            let mut items = vec![owned(
                None::<PathBuf>,
                popover_choice(
                    Icon::Grid.handle(),
                    "All projects",
                    cards(board.map_or(0, |board| board.items.len())),
                    self.scope.is_none(),
                    Action::Scope(None),
                ),
            )];
            items.extend(projects.iter().map(|project| {
                let repository = project.repository.clone();
                owned(
                    Some(repository.clone()),
                    popover_choice(
                        Icon::Folder.handle(),
                        project.name.as_str(),
                        cards(counts.get(&repository).copied().unwrap_or_default()),
                        self.scope.as_ref() == Some(&project.repository),
                        Action::Scope(Some(repository)),
                    ),
                )
            }));
            widget::scrollable(pointer_moves_focus(
                widget::column::with_children(items).width(SCOPE_MENU_WIDTH),
            ))
            .height(Length::Shrink)
            .into()
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            Close::new(
                Action::ScopeMenu(false),
                widget::Id::new(SCOPE_CONTROL_ID),
                Action::Dismiss,
            ),
        )
    }

    /// How many cards are shown, and what the board could not read.
    ///
    /// One line, however many projects share a problem: GitHub's rate limit
    /// is the account's, so every project reports it at once. The projects
    /// and their exact reasons are a click away.
    fn status(&self) -> Option<Element<'_, Action>> {
        self.board.as_ref()?;
        // The daemon sends a board only when it changes, so its age says
        // nothing about how current it is; a live subscription is current.
        let mut parts: Vec<Element<'_, Action>> = if self.shows_next_step() {
            self.next_counts().into_iter().collect()
        } else {
            vec![
                design::caption(cards(self.visible().count()))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            ]
        };
        if let Some(error) = &self.error {
            // A pin the user asked for, which they may make again.
            parts.push(
                widget::container(notice(error, design::warning_text))
                    .width(Length::FillPortion(1))
                    .into(),
            );
        }
        if let Some(problems) = self.unread(self.scope.as_deref()) {
            parts.push(
                widget::container(problems)
                    .width(Length::FillPortion(2))
                    .into(),
            );
        }
        (!parts.is_empty()).then(|| {
            widget::row::with_children(parts)
                .spacing(space::M)
                .align_y(Alignment::Center)
                .into()
        })
    }

    /// The first of the board's problems, opening all of them with the
    /// projects each affects. Its count and chevron keep their room; the
    /// summary fades into what is left, and the details hold all of it.
    fn problems_view<'a>(&'a self, problems: Vec<Problem<'a>>) -> Option<Element<'a, Action>> {
        let first = problems.first()?;
        let summary = first.summary();
        let count = match problems.len() {
            1 if first.projects.len() > 1 => Some(projects(first.projects.len())),
            1 => None,
            more => Some(format!("+{} more", more - 1)),
        };
        let open = self.problems_open;
        let name = format!(
            "{summary}{}. {} details",
            count
                .as_deref()
                .map(|count| format!(", {count}"))
                .unwrap_or_default(),
            if open { "Hide" } else { "Show" },
        );
        let mut trail = Vec::with_capacity(2);
        trail.extend(count.map(|count| {
            design::caption(format!("· {count}"))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into()
        }));
        trail.push(
            widget::icon(
                if open {
                    Icon::ChevronUp
                } else {
                    Icon::ChevronDown
                }
                .handle(),
            )
            .size(design::COMPACT_ICON_SIZE)
            .into(),
        );
        // The count and chevron stay beside the summary, which fades where
        // the header runs out of room. Quieter than the cards: only the icon
        // is in the warning colour.
        let line = vec![
            warning_icon(),
            crate::ui_controls::trailing(
                crate::ui_controls::FadeText::caption(summary)
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
                widget::row::with_children(trail)
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
                space::XS,
            ),
        ];
        let anchor = widget::button::custom(
            widget::row::with_children(line)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        )
        .name(name)
        .id(widget::Id::new(PROBLEMS_CONTROL_ID))
        .class(crate::ui_controls::control_style(open, None))
        .padding([space::XXS, space::XS])
        .on_press(Action::Problems(!open));
        // The summary fades where the toolbar runs out of room, so the
        // tooltip says what pressing it shows.
        let anchor = crate::interaction::tooltip(
            anchor,
            if open {
                "Hide problems"
            } else {
                "Show problems"
            },
        );
        let content = open.then(|| {
            let mut sections = Vec::with_capacity(problems.len() * 2);
            for (index, problem) in problems.iter().enumerate() {
                if index > 0 {
                    sections.push(design::horizontal_rule());
                }
                sections.push(problem_details(problem));
            }
            widget::container(crate::ui_controls::popover_scroll(
                widget::column::with_children(sections).spacing(space::S),
                widget::Id::new("work-problems"),
                PROBLEMS_MAX_HEIGHT,
                crate::ui_controls::SCROLLING_FRAME,
            ))
            .width(crate::ui_controls::scrolling_width(PROBLEMS_WIDTH))
            .into()
        });
        Some(crate::ui_controls::scrolling_popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            Close::new(
                Action::Problems(false),
                widget::Id::new(PROBLEMS_CONTROL_ID),
                Action::Dismiss,
            ),
        ))
    }

    fn board_view(&self, width: f32) -> Element<'_, Action> {
        let mut columns: [Vec<&Item>; 5] = Default::default();
        for item in self.visible() {
            columns[column_index(item.column)].push(item);
        }
        let gutter = space::L * 2.0 + space::S * 4.0;
        let fits = width - gutter >= COLUMN_MIN_WIDTH * Column::ALL.len() as f32;
        let column_width = if fits {
            Length::FillPortion(1)
        } else {
            Length::Fixed(COLUMN_WIDTH)
        };
        let lanes = Column::ALL
            .into_iter()
            .zip(columns)
            .map(|(column, items)| self.lane(column, items, column_width))
            .collect::<Vec<_>>();
        let row = widget::row::with_children(lanes)
            .spacing(space::S)
            .height(Length::Fill)
            .padding(Padding::from([space::M, space::L]));
        if fits {
            row.width(Length::Fill).into()
        } else {
            crate::interaction::horizontal_wheel_around_vertical(
                widget::scrollable::horizontal(row)
                    .direction(iced::widget::scrollable::Direction::Horizontal(
                        design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
        }
    }

    fn lane<'a>(
        &'a self,
        column: Column,
        items: Vec<&'a Item>,
        width: Length,
    ) -> Element<'a, Action> {
        // The lane's dot and name stand on its cards' glyph and title
        // columns: past the lane's inset, the cards' inset and their own.
        let header = widget::row::with_children(vec![
            crate::ui_controls::icon_slot(
                widget::container(widget::Space::new().width(space::S).height(space::S))
                    .class(dot(column_tone(column))),
            ),
            crate::interaction::tooltip(design::heading(column.label()), lane_meaning(column)),
            // An empty lane says so beneath; a zero badge would only repeat it.
            if items.is_empty() {
                widget::Space::new().into()
            } else {
                crate::ui_controls::count_badge(items.len().to_string(), Default::default())
            },
        ])
        .spacing(design::list::GAP)
        .align_y(Alignment::Center)
        .padding([space::XS, CARD_LIST_INSET + space::S]);
        let body: Element<'a, Action> = if items.is_empty() {
            widget::container(
                design::caption(empty_lane(column))
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            // On the lane name's column.
            .padding(
                Padding::new(space::S)
                    .top(space::S + space::XS)
                    .left(CARD_LIST_INSET + space::S + design::list::TEXT_INDENT),
            )
            .width(Length::Fill)
            .into()
        } else {
            // Cards scroll in the open lane right up to its heading, so a
            // card crossing either edge fades into the lane rather than
            // being sliced there. The gap below the heading scrolls with
            // them.
            crate::interaction::overflow_fade_y(
                crate::ui_controls::keep_in_place(
                    widget::scrollable(
                        widget::container(
                            crate::ui_controls::culled_column(card_keys(&items), move |index| {
                                self.card(items[index])
                            })
                            .spacing(space::S)
                            .estimate(CARD_ESTIMATE)
                            .keep_built(self.open_menu_key()),
                        )
                        // Room on every side for the ring keyboard focus
                        // draws around a card, at either end of the lane.
                        .padding(design::with_vertical_rail(Padding::new(CARD_LIST_INSET))),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Fill),
                ),
                lane_fill,
            )
        };
        widget::container(
            widget::column::with_children(vec![header.into(), body]).height(Length::Fill),
        )
        // The lane's own inset at the bottom keeps the fade there inside its
        // rounded corners.
        .padding(Padding::from([space::XS, 0.0, space::XS, space::XS]))
        .width(width)
        .height(Length::Fill)
        .class(design::surface(
            Some(lane_fill),
            [design::RADIUS_M; 4],
            false,
        ))
        .into()
    }

    fn list_view(&self) -> Element<'_, Action> {
        let items = self.visible().collect::<Vec<_>>();
        if items.is_empty() {
            return self.no_match();
        }
        // As in a lane: a row crossing either edge fades into the pane
        // rather than being sliced there.
        crate::interaction::overflow_fade_y(
            crate::ui_controls::keep_in_place(
                widget::scrollable(
                    widget::container(
                        crate::ui_controls::culled_column(card_keys(&items), move |index| {
                            self.row(items[index])
                        })
                        .spacing(space::XS)
                        .estimate(ROW_ESTIMATE)
                        .keep_built(self.open_menu_key()),
                    )
                    .padding(design::with_vertical_rail(Padding::from([
                        space::M,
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

    /// The card whose menu is open stays built while it scrolls away, so
    /// its menu stays open and closes on a click elsewhere.
    fn open_menu_key(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .map(|card| card_key(&card.project, &card.key))
    }

    fn no_match(&self) -> Element<'_, Action> {
        if self.filter.query().trim().is_empty() {
            placeholder("No work in progress")
                .icon(Icon::Branch.handle())
                .detail("Worktrees, branches with commits and your open pull requests appear here.")
                .into()
        } else {
            placeholder("No cards match")
                .icon(Icon::Search.handle())
                .detail(format!(
                    "Nothing in scope mentions “{}”.",
                    self.filter.query().trim()
                ))
                .into()
        }
    }

    /// A board card: what the work is called, the names that place it, then
    /// marks for what may need the user, its agents and how long ago it last
    /// moved. It says what a list row says, stacked to the lane's width.
    fn card<'a>(&'a self, item: &'a Item) -> Element<'a, Action> {
        let card = CardRef::of(item);
        let destination = primary_destination(item);
        let mut top = vec![
            design::heading(title(item))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .ellipsize(iced::widget::text::Ellipsize::End(
                    iced::advanced::text::EllipsizeHeightLimit::Lines(2),
                ))
                .width(Length::Fill)
                .into(),
        ];
        if item.pinned {
            top.push(pinned_mark(item));
        }
        top.push(self.card_menu(item, &card));
        // The glyph centres on the title's first line, and the lines beneath
        // start on the title's column, as a list row's caption does.
        let (state_holds, evidence_holds) = self.card_holds(&card, item);
        let mut lines = vec![
            crate::ui_controls::leading_first_line(
                status_glyph(item, state_holds),
                widget::row::with_children(top)
                    .spacing(space::XS)
                    .align_y(Alignment::Start),
                design::LINE_BODY,
            )
            .into(),
        ];
        let names = self.names(item);
        lines.push(
            crate::ui_controls::on_label_column(
                widget::row::with_children(vec![
                    with_tip(
                        crate::ui_controls::FadeText::caption(names.join(" · "))
                            .width(Length::Fill)
                            .into(),
                        details(item),
                    ),
                    self.age(item),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            )
            .into(),
        );
        let marks = self.marks(item, state_holds, evidence_holds);
        if !marks.is_empty() || !item.sessions.is_empty() {
            let mut parts = marks;
            parts.push(widget::Space::new().width(Length::Fill).into());
            parts.extend(self.agents(item));
            lines.push(
                crate::ui_controls::on_label_column(
                    widget::row::with_children(parts)
                        .spacing(space::XS)
                        .align_y(Alignment::Center),
                )
                .into(),
            );
        }
        if let Some((said, action)) = self.send_back_line(item, true) {
            lines.push(crate::ui_controls::on_label_column(said).into());
            lines.extend(action.map(|action| crate::ui_controls::on_label_column(action).into()));
        }
        let content = widget::column::with_children(lines).spacing(space::XS);
        let selected = self.menu.as_ref() == Some(&card);
        let button = widget::button::custom(content)
            .name(self.open_name(item, state_holds))
            .id(card.control_id("open"))
            .class(card_style(selected))
            .padding(space::S)
            .width(Length::Fill)
            .on_press(Action::Open(card.clone(), destination.clone()));
        owned(
            (card.clone(), destination),
            widget::mouse_area(button).on_right_press(Action::CardMenu(card)),
        )
    }

    /// A list row: what the work is called, with marks for what may need the
    /// user and its agents, then the number, branch and project that name
    /// it. Its folder and how far it
    /// has gone from its base are on hover; its column is said only where
    /// its glyph and age leave it unsaid.
    fn row<'a>(&'a self, item: &'a Item) -> Element<'a, Action> {
        let card = CardRef::of(item);
        let destination = primary_destination(item);
        let (state_holds, evidence_holds) = self.card_holds(&card, item);
        let mut title = vec![
            status_glyph(item, state_holds),
            crate::ui_controls::FadeText::heading(title(item))
                .width(Length::Fill)
                .into(),
        ];
        title.extend(self.marks(item, state_holds, evidence_holds));
        // Its agents, as on a card: pressing the mark focuses the one most
        // in need of the user.
        title.extend(self.agents(item));
        if item.pinned {
            title.push(pinned_mark(item));
        } else if let Some(column) = quiet_column(item.column) {
            title.push(
                design::caption(column)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        title.push(self.age(item));
        title.push(self.card_menu(item, &card));
        let names = self.names(item);
        let mut lines = vec![
            widget::row::with_children(title)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        // The second line ends before the age and menu column, so a long
        // branch never runs under them.
        if !names.is_empty() {
            lines.push(
                widget::container(with_tip(
                    crate::ui_controls::FadeText::caption(names.join(" · "))
                        .width(Length::Fill)
                        .into(),
                    details(item),
                ))
                // On the title's column, past the glyph's.
                .padding(Padding::ZERO.left(design::list::TEXT_INDENT))
                .into(),
            );
        }
        if let Some((said, action)) = self.send_back_line(item, false) {
            let mut parts = vec![said];
            parts.extend(action);
            lines.push(
                crate::ui_controls::on_label_column(
                    widget::row::with_children(parts)
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                )
                .into(),
            );
        }
        let selected = self.menu.as_ref() == Some(&card);
        let button =
            widget::button::custom(widget::column::with_children(lines).spacing(space::XXS))
                .name(self.open_name(item, state_holds))
                .id(card.control_id("open"))
                .class(card_style(selected))
                .padding([space::XS + space::XXS, space::S])
                .width(Length::Fill)
                .on_press(Action::Open(card.clone(), destination.clone()));
        owned(
            (card.clone(), destination),
            widget::mouse_area(button).on_right_press(Action::CardMenu(card)),
        )
    }

    /// What became of the problems of the card's pull request, while it is
    /// open.
    fn send_back(&self, item: &Item) -> Option<&SendBack> {
        let pull_request = item
            .pull_request
            .as_ref()
            .filter(|pull_request| pull_request.state == PullRequestState::Open)?;
        self.sent_back.get(&item.project)?.get(&pull_request.number)
    }

    /// The line that says so, whole on a card, which `wraps` it, and the
    /// control that starts another agent where the person closed the one
    /// that had it.
    fn send_back_line<'a>(
        &'a self,
        item: &'a Item,
        wraps: bool,
    ) -> Option<(Element<'a, Action>, Option<Element<'a, Action>>)> {
        let state = self.send_back(item)?;
        let label = state.label()?;
        let ink: fn(&Theme) -> iced::widget::text::Style = if state.needs_you() {
            design::warning_text
        } else {
            design::muted_text
        };
        let ink = cosmic::theme::Text::Custom(ink);
        let said = if wraps {
            design::caption(label)
                .class(ink)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into()
        } else {
            crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(label.clone())
                    .class(ink)
                    .width(Length::Fill),
                label,
            )
        };
        let number = item.pull_request.as_ref()?.number;
        let action = (*state == SendBack::AgentClosed).then(|| {
            let card = CardRef::of(item);
            owned(
                (card.clone(), number),
                widget::button::custom(
                    design::caption("Start an agent").wrapping(iced::widget::text::Wrapping::None),
                )
                .name(format!("Start an agent for #{number}"))
                .class(crate::ui_controls::control_style(false, None))
                .padding([space::XXS, space::S])
                .on_press(Action::StartAgent(card, number)),
            )
        });
        Some((said, action))
    }

    /// What pressing the card opens and how it stands, aloud.
    fn open_name(&self, item: &Item, holds: Holds) -> String {
        let name = open_name(item, holds);
        match self.send_back(item).and_then(SendBack::label) {
            Some(label) => format!("{name}. {label}"),
            None => name,
        }
    }

    /// How long ago the card's last activity was, in a column of its own so
    /// the rows' ages line up, with what it was and when on hover.
    fn age<'a>(&'a self, item: &'a Item) -> Element<'a, Action> {
        let calendar = Calendar::at_unix_ms(self.now_unix_ms);
        let at = Some(activity_at(item))
            .filter(|at| *at != 0)
            .and_then(crate::ui_controls::timestamp_ms);
        let age = widget::container(
            design::caption(at.map_or_else(|| "—".to_owned(), |at| calendar.compact(at).text))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None),
        )
        .width(AGE_WIDTH)
        .align_x(iced::alignment::Horizontal::Right);
        match &item.last_activity {
            Some(activity) => match crate::ui_controls::timestamp_ms(activity.at_unix_ms) {
                Some(at) => crate::interaction::tooltip(
                    age,
                    crate::interaction::RichTip::new(format!(
                        "{} {}",
                        activity_label(activity.source),
                        calendar.recent(at).in_sentence()
                    ))
                    .note(calendar.full(at)),
                ),
                None => age.into(),
            },
            None => age.into(),
        }
    }

    /// The quiet line beneath a card's title, in words: its pull request's
    /// number, its branch when the title is not that, then its project and
    /// Linear ticket. `#212 · feat/search · atlas · ENG-12`.
    fn names(&self, item: &Item) -> Vec<String> {
        let mut names = Vec::with_capacity(4);
        if let Some(pull_request) = &item.pull_request {
            names.push(format!("#{}", pull_request.number));
        }
        if item.words().is_some() {
            names.push(name(item).to_owned());
        }
        names.extend(self.context(item));
        names
    }

    /// What places a card among the others in words: its project while every
    /// project is shown, and its Linear ticket.
    fn context(&self, item: &Item) -> Vec<String> {
        let mut context = Vec::with_capacity(2);
        if self.scope.is_none() {
            context.push(item.project_name.clone());
        }
        if let Some(identifier) = item
            .linear
            .as_ref()
            .and_then(|ticket| ticket.identifier.clone())
        {
            context.push(identifier);
        }
        context
    }

    /// Glyphs for what is true of a card now and may need the user, each
    /// saying itself on hover: how its commit differs from its open pull
    /// request, that pull request's checks and review, and its worktree's
    /// uncommitted changes, conflicts and unreadable status, in the order a
    /// conversation's Work list marks them. A card with none of them has no
    /// marks.
    fn marks<'a>(
        &'a self,
        item: &'a Item,
        state_holds: Holds,
        evidence_holds: Holds,
    ) -> Vec<Element<'a, Action>> {
        let size = design::COMPACT_ICON_SIZE;
        let mut marks = Vec::new();
        if let Some(pull_request) = &item.pull_request {
            let state = crate::sidebar::WorktreePullRequestState::from_work(pull_request);
            // The leading glyph gives the state unless an agent's activity
            // has its place; then a small glyph among the marks says it.
            if !status_glyph_is_pull_request(item) {
                marks.push(crate::interaction::tooltip(
                    crate::ui_controls::pull_request_state_glyph(
                        state_holds.shown(Some(state)),
                        size,
                    ),
                    pull_request_words(state, state_holds),
                ));
            }
            if pull_request.state == PullRequestState::Open && item.worktree.is_some() {
                marks.extend(
                    item.head_comparison
                        .map(crate::ui_controls::HeadMark::of)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|mark| mark.glyph(size)),
                );
            }
            if state_holds.shows(state) && evidence_holds.shows(state) {
                marks.extend(pull_request_badges(pull_request));
            }
        }
        if let Some(dirty) = &item.dirty {
            if dirty.conflicted > 0 {
                marks.push(crate::interaction::tooltip(
                    sized_glyph(Icon::Warning, design::destructive_color, size),
                    match dirty.conflicted {
                        1 => "1 conflicted file".to_owned(),
                        count => format!("{count} conflicted files"),
                    },
                ));
            }
            if dirty.paths > 0 {
                marks.push(crate::ui_controls::uncommitted_glyph(
                    crate::ui_controls::uncommitted_label(u64::from(dirty.paths), ""),
                    size,
                ));
            }
        }
        if let Some(error) = &item.error {
            marks.push(crate::interaction::tooltip(
                sized_glyph(Icon::Warning, design::destructive_color, size),
                format!("Its status could not be read: {error}"),
            ));
        }
        marks
    }

    /// The card's agents and terminals as the sidebar draws a channel's: the
    /// mark of the one most worth seeing, with how many there are. It lists
    /// them on hover and focuses the one most in need of the user when
    /// pressed; the card's menu focuses any of them.
    fn agents<'a>(&'a self, item: &'a Item) -> Option<Element<'a, Action>> {
        let urgent = urgent_sessions(item);
        let first = urgent.first()?;
        let mut members = crate::sidebar::ChannelMembers::default();
        for (index, session) in urgent.iter().enumerate() {
            let state = crate::sidebar::ChannelMemberState::of(session.state, false);
            let member = match session.provider {
                Some(provider) => crate::sidebar::ChannelMember::Agent(provider, state),
                None => crate::sidebar::ChannelMember::Terminal,
            };
            // The mark shows the session pressing it focuses.
            if index == 0 {
                members.add_lead(member);
            } else {
                members.add(member);
            }
        }
        let mark = crate::sidebar::members_mark(
            &members,
            crate::sidebar::MembersGround::Row,
            crate::sidebar::RowInk::Full,
        )?;
        let names = self.untitled_session_names(item);
        let lead = format!(
            "Focus {}, {}",
            name_of(&names, first),
            session_state(first, self.now_unix_ms)
        );
        let name = match urgent.len() {
            1 => lead,
            _ => format!("{lead}; {}", members.description()),
        };
        Some(crate::interaction::tooltip(
            owned(
                first.id,
                widget::button::custom(mark)
                    .name(name)
                    .class(crate::ui_controls::control_style(false, None))
                    .padding([space::XXS, space::XS])
                    .on_press(Action::FocusSession(CardRef::of(item), first.id)),
            ),
            self.sessions_tip(item),
        ))
    }

    /// Each session on a card and what it is doing, a line each: the most
    /// urgent first, within what a tooltip can show.
    pub(crate) fn sessions_tip(&self, item: &Item) -> String {
        let urgent = urgent_sessions(item);
        let names = self.untitled_session_names(item);
        let mut tip = urgent
            .iter()
            .take(MARK_SESSIONS)
            .map(|session| {
                format!(
                    "{}: {}",
                    name_of(&names, session),
                    session_state(session, self.now_unix_ms)
                )
            })
            .collect::<Vec<_>>();
        if urgent.len() > MARK_SESSIONS {
            tip.push(format!("and {} more", urgent.len() - MARK_SESSIONS));
        }
        tip.join("\n")
    }

    /// The card's actions: open what it names, and move it between columns.
    fn card_menu<'a>(&'a self, item: &'a Item, card: &CardRef) -> Element<'a, Action> {
        let open = self.menu.as_ref() == Some(card);
        let anchor = icon_button(Icon::More, "Card actions")
            .compact()
            .id(card.control_id("actions"))
            .selected(open)
            .on_press(Action::Menu(card.clone(), !open));
        let content = open.then(|| {
            let mut items: Vec<Element<'a, Action>> = Vec::new();
            // Getting to an agent that waits comes first.
            let urgent = urgent_sessions(item);
            let names = self.untitled_session_names(item);
            for session in urgent.iter().take(MENU_AGENTS) {
                let icon = session.provider.map_or_else(
                    || Icon::Terminal.handle(),
                    crate::ui_controls::provider_icon,
                );
                let label = format!("Focus {}", name_of(&names, session));
                let state = session_state(session, self.now_unix_ms);
                items.push(owned(
                    MenuTarget::Session(session.id),
                    popover_item(
                        icon,
                        label.clone(),
                        state.clone(),
                        Action::FocusSession(card.clone(), session.id),
                    )
                    .name(format!("{label}, {state}")),
                ));
            }
            let agents = items.len();
            // The rest are in the worktree, the least urgent of them.
            let more = urgent.len().saturating_sub(MENU_AGENTS);
            if let Some(worktree) = &item.worktree {
                let path = &worktree.path;
                let destination = Destination::Worktree(path.clone());
                items.push(owned(
                    MenuTarget::Destination(destination.clone()),
                    popover_item(
                        Icon::OpenFolder.handle(),
                        "Open worktree",
                        match more {
                            0 => crate::ui_controls::display_path(path).to_string(),
                            more => format!(
                                "{more} more {} there · {}",
                                if more == 1 { "session" } else { "sessions" },
                                crate::ui_controls::display_path(path)
                            ),
                        },
                        Action::OpenDestination(card.clone(), destination.clone()),
                    ),
                ));
            }
            if let Some(destination @ Destination::PullRequest { number, .. }) =
                pr_destination(item)
            {
                items.push(owned(
                    MenuTarget::Destination(destination.clone()),
                    popover_item(
                        Icon::PullRequest.handle(),
                        "Open pull request",
                        format!("#{number}"),
                        Action::OpenDestination(card.clone(), destination),
                    ),
                ));
            }
            if let Some(ticket) = &item.linear
                && let Some(url) = &ticket.url
            {
                items.push(owned(
                    MenuTarget::Url(url.clone()),
                    popover_item(
                        Icon::Browser.handle(),
                        "Open Linear issue",
                        ticket.identifier.clone().unwrap_or_default(),
                        Action::OpenUrl(card.clone(), url.clone()),
                    ),
                ));
            }
            if let Some(branch) = &item.branch {
                let action =
                    copy_branch(item).map(|branch| Action::Copy(card.clone(), branch.clone()));
                let enabled = action.is_some();
                let control = popover_item(
                    Icon::Copy.handle(),
                    "Copy branch name",
                    branch.as_str(),
                    Action::Copy(card.clone(), branch.clone()),
                )
                .on_press_maybe(action);
                items.push(owned(
                    MenuTarget::Copy(branch.clone()),
                    if enabled {
                        control.into()
                    } else {
                        crate::interaction::tooltip(control, "This branch name is not valid UTF-8")
                    },
                ));
            }
            // The agents are set apart from what opens or copies the card's
            // work, when it has any; the columns from everything above them.
            if agents > 0 && items.len() > agents {
                items.insert(agents, design::horizontal_rule());
            }
            if !items.is_empty() {
                items.push(design::horizontal_rule());
            }
            for column in Column::ALL {
                let current = item.pinned && item.column == column;
                let description = if current {
                    "Pinned here"
                } else if column == item.derived {
                    "Where its state puts it"
                } else {
                    "Pin here"
                };
                items.push(owned(
                    MenuTarget::Pin(Some(column)),
                    popover_item(
                        if current {
                            Icon::Check.handle()
                        } else {
                            Icon::Board.handle()
                        },
                        column.label(),
                        description,
                        Action::Pin(card.clone(), Some(column)),
                    )
                    .on_press_maybe((!current).then(|| Action::Pin(card.clone(), Some(column)))),
                ));
            }
            if item.pinned {
                items.push(owned(
                    MenuTarget::Pin(None),
                    popover_item(
                        Icon::Undo.handle(),
                        "Unpin",
                        format!("Return to {}", item.derived.label()),
                        Action::Pin(card.clone(), None),
                    ),
                ));
            }
            pointer_moves_focus(widget::column::with_children(items).width(CARD_MENU_WIDTH))
        });
        owned(
            card.clone(),
            popover(
                anchor,
                content,
                widget::popover::Position::Bottom,
                Close::new(
                    Action::Menu(card.clone(), false),
                    self.menu_opener(card),
                    Action::Dismiss,
                ),
            ),
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
enum MenuTarget {
    Session(TerminalId),
    Destination(Destination),
    Url(String),
    Copy(String),
    Pin(Option<Column>),
}

/// The pane's views: what comes next, the board's two layouts, the project
/// checkouts, the candidates while the window offers them, and the agents.
pub fn layout_switch<'a>(current: Layout, candidates: bool) -> Element<'a, Action> {
    let mut views = vec![
        icon_button(Icon::Inbox, "Next step")
            .selected(current == Layout::NextStep)
            .on_press(Action::Layout(Layout::NextStep))
            .into(),
        icon_button(Icon::Board, "Board")
            .selected(current == Layout::Board)
            .on_press(Action::Layout(Layout::Board))
            .into(),
        icon_button(Icon::List, "List, newest first")
            .selected(current == Layout::List)
            .on_press(Action::Layout(Layout::List))
            .into(),
        icon_button(Icon::Worktree, "Worktrees")
            .selected(current == Layout::Worktrees)
            .on_press(Action::Layout(Layout::Worktrees))
            .into(),
    ];
    if candidates {
        views.push(
            icon_button(Icon::DraftPullRequest, "Candidates")
                .selected(current == Layout::Candidates)
                .on_press(Action::Layout(Layout::Candidates))
                .into(),
        );
    }
    views.push(
        icon_button(Icon::Agent, "Agents")
            .selected(current == Layout::Agents)
            .on_press(Action::Layout(Layout::Agents))
            .into(),
    );
    crate::ui_controls::segmented_controls(views)
}

/// Clipboard text cannot preserve an invalid branch name's raw bytes.
fn copy_branch(item: &Item) -> Option<&String> {
    if let ItemKey::Branch(identity) = &item.key
        && crate::work::branch_name(identity).to_str().is_none()
    {
        return None;
    }
    item.branch.as_ref()
}

/// Whether `query`, already lowercase, appears in anything the card shows.
/// What a query is matched against: the title, branch, project, worktree
/// path, pull request number and Linear ticket, one per line so no match
/// spans two of them.
fn search_text(item: &Item) -> String {
    let mut fields = vec![item.project_name.clone()];
    match &item.branch {
        Some(branch) => fields.push(branch.clone()),
        None => fields.push("detached".to_owned()),
    }
    fields.extend(
        item.worktree
            .as_ref()
            .map(|worktree| worktree.path.to_string_lossy().into_owned()),
    );
    if let Some(pull_request) = &item.pull_request {
        fields.push(format!("#{}", pull_request.number));
    }
    fields.extend(item.words().map(str::to_owned));
    if let Some(ticket) = &item.linear {
        fields.extend(ticket.identifier.clone());
        fields.extend(ticket.title.clone());
    }
    fields.join("\n").to_lowercase()
}

/// How long the cards keep their order once sorted. Each edit an agent makes
/// renews its card's activity, so two agents at work would otherwise swap
/// their cards on every board.
const RESORT_AFTER_MS: u64 = 60 * 1000;

/// The order to show `board`'s cards in, and when it was sorted. The
/// daemon's order is newest activity first; it is taken when cards come or
/// go, and once [`RESORT_AFTER_MS`] has passed since `sorted_at_unix_ms`.
/// Until then each card keeps its place in `shown`, the board before and its
/// order, so a card the user is about to press holds still while its
/// activity changes.
fn settled_order(
    shown: Option<(&Board, &[usize])>,
    sorted_at_unix_ms: Option<u64>,
    board: &Board,
) -> (Vec<usize>, u64) {
    let now = board.generated_at_unix_ms;
    let sorted = || ((0..board.items.len()).collect(), now);
    let Some((shown, order)) = shown else {
        return sorted();
    };
    if sorted_at_unix_ms.is_none_or(|at| now.saturating_sub(at) >= RESORT_AFTER_MS)
        || shown.items.len() != board.items.len()
        || order.len() != board.items.len()
    {
        return sorted();
    }
    let at: std::collections::HashMap<(&std::path::Path, &ItemKey), usize> = board
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| ((item.project.as_path(), &item.key), index))
        .collect();
    let kept: Option<Vec<usize>> = order
        .iter()
        .map(|index| {
            let item = shown.items.get(*index)?;
            at.get(&(item.project.as_path(), &item.key)).copied()
        })
        .collect();
    match kept {
        Some(kept) => (kept, sorted_at_unix_ms.unwrap_or(now)),
        // A card left and another came: the board is a different one.
        None => sorted(),
    }
}

fn column_index(column: Column) -> usize {
    Column::ALL
        .iter()
        .position(|candidate| *candidate == column)
        .expect("every column is listed")
}

fn column_tone(column: Column) -> Toned {
    match column {
        Column::Active => design::success_color,
        Column::InProgress => design::muted_icon_color,
        Column::InReview => design::accent_color,
        Column::Landed => merged_color,
        Column::Stale => design::muted_color,
    }
}

/// Landed work takes the tone merged pull requests have everywhere.
fn merged_color(theme: &Theme) -> iced::Color {
    crate::sidebar::WorktreePullRequestState::Merged.color(theme)
}

/// When a card is in `column`, shown over the lane's name.
fn lane_meaning(column: Column) -> &'static str {
    match column {
        Column::Active => "An agent works here, or something changed in the last three hours",
        Column::InProgress => "Commits or changes, but no pull request ready for review",
        Column::InReview => "An open pull request that isn't a draft",
        Column::Landed => "Merged, with nothing left here beyond it",
        Column::Stale => "Nothing has happened here for days",
    }
}

fn empty_lane(column: Column) -> &'static str {
    match column {
        Column::Active => "Nothing changed in the last few hours",
        Column::InProgress => "No local work without a review",
        Column::InReview => "No pull requests waiting for review",
        Column::Landed => "Nothing merged is left to clean up",
        Column::Stale => "Nothing has gone quiet",
    }
}

fn lane_fill(theme: &Theme) -> iced::Color {
    design::sunken(theme)
}

fn dot(tone: Toned) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| widget::container::Style {
        background: Some(iced::Background::Color(tone(theme))),
        border: iced::Border {
            radius: 4.0.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Whether the card's leading glyph is its pull request's state, rather than
/// an agent's activity or a branch.
fn status_glyph_is_pull_request(item: &Item) -> bool {
    matches!(Leading::of(item), Leading::PullRequest(_))
}

/// What the card's leading glyph says at a glance: an agent waiting, else a
/// working one, else one that waits for its background work, else the pull
/// request's state, else anything a finished agent left running, else a
/// branch.
enum Leading<'a> {
    Working,
    /// The most urgent wait among the card's agents.
    Waiting(crate::sidebar::AttentionState),
    /// Something an agent left running, with nobody at work.
    Background,
    PullRequest(&'a crate::work::PullRequest),
    Branch,
}

impl<'a> Leading<'a> {
    /// An agent waiting on the user outranks one at work, as everywhere an
    /// agent's state is summarised.
    fn of(item: &'a Item) -> Self {
        let most_urgent = item
            .sessions
            .iter()
            .filter_map(|session| crate::sidebar::AttentionState::of_activity(session.state))
            .max();
        if let Some(state) = most_urgent.filter(|state| state.waits_on_user()) {
            Self::Waiting(state)
        } else if most_urgent == Some(crate::sidebar::AttentionState::Working) {
            Self::Working
        } else if item.sessions.iter().any(|session| {
            // One that finished, and only left something running, doesn't
            // stand in the way of what its work came to.
            session.state == ActivityState::Background
        }) {
            Self::Background
        } else if let Some(pull_request) = &item.pull_request {
            Self::PullRequest(pull_request)
        } else if most_urgent == Some(crate::sidebar::AttentionState::Background) {
            Self::Background
        } else {
            Self::Branch
        }
    }
}

/// What a card is called: what its work is, in the words its pull request,
/// its commits or its agent have for it, else its name.
fn title(item: &Item) -> &str {
    item.words().unwrap_or_else(|| name(item))
}

/// The name of a card's work in Git: its branch, else the folder of a linked
/// checkout whose HEAD is detached, which says more about what it is for than
/// that it is detached; the glyph's tooltip and the card's accessible name
/// say that. The primary checkout's folder is the project's own name, so a
/// detached one there is said to be detached.
pub(crate) fn name(item: &Item) -> &str {
    if let Some(branch) = &item.branch {
        return branch;
    }
    item.worktree
        .as_ref()
        .filter(|worktree| !worktree.primary)
        .and_then(|worktree| worktree.path.file_name())
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("Detached HEAD")
}

/// A card's accessible name: what pressing it opens, and its state and
/// column, which no word on it draws.
fn open_name(item: &Item, holds: Holds) -> String {
    let glyph = match Leading::of(item) {
        Leading::Working => "An agent is working".to_owned(),
        Leading::Waiting(state) => format!("An agent is {}", state.in_sentence()),
        Leading::Background => format!(
            "An agent is {}",
            crate::sidebar::AttentionState::Background.in_sentence()
        ),
        Leading::PullRequest(pull_request) => pull_request_words_in_sentence(
            crate::sidebar::WorktreePullRequestState::from_work(pull_request),
            holds,
        ),
        Leading::Branch if item.branch.is_none() => "Detached worktree".to_owned(),
        Leading::Branch if item.worktree.is_some() => "Worktree".to_owned(),
        Leading::Branch => "Branch".to_owned(),
    };
    format!(
        "Open {}, {glyph}, {}",
        spoken_label(item),
        item.column.label()
    )
}

/// Says that the work is being read, where there is nothing to show yet.
pub(crate) fn reading<'a, Message: Clone + 'a>() -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(vec![
            crate::ui_controls::activity_spinner(14.0, design::muted_color),
            design::body("Reading your work…")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .center(Length::Fill)
    .into()
}

/// A card's sessions, the one most in need of the user first: waiting for
/// permission, an answer or input, then working, then the rest, each kind in
/// the board's order.
pub(crate) fn urgent_sessions(item: &Item) -> Vec<&crate::work::Session> {
    let mut sessions = item.sessions.iter().collect::<Vec<_>>();
    sessions.sort_by_key(|session| {
        std::cmp::Reverse(crate::sidebar::AttentionState::of_activity(session.state))
    });
    sessions
}

/// The title or the label assigned to an untitled session.
fn name_of<'a>(
    names: &'a HashMap<TerminalId, Cow<'a, str>>,
    session: &'a crate::work::Session,
) -> &'a str {
    names
        .get(&session.id)
        .map_or_else(|| session_label(session), Cow::as_ref)
}

/// What a session calls itself: its title, else its provider.
fn session_label(session: &crate::work::Session) -> &str {
    session.title.as_deref().unwrap_or_else(|| {
        session
            .provider
            .map_or("Terminal", |provider| provider.label())
    })
}

/// What a session does, naming what an agent that does nothing itself left
/// running, or when it runs again.
fn session_state(session: &crate::work::Session, now: u64) -> Cow<'static, str> {
    match &session.background {
        Some(background) => background.sentence(session.state, now).into(),
        _ => session.state.words().unwrap_or("Idle").into(),
    }
}

fn status_glyph<'a>(item: &Item, holds: Holds) -> Element<'a, Action> {
    crate::interaction::tooltip(leading_glyph(item, holds), status_words(item, holds))
}

/// What a pull request's state glyph says: its state, or once no recent read
/// confirms it, what it was and when GitHub last said so.
pub(crate) fn pull_request_words(
    state: crate::sidebar::WorktreePullRequestState,
    holds: Holds,
) -> String {
    if holds.shows(state) {
        format!("{} pull request", state.label())
    } else {
        holds.lapsed_words(Some(state))
    }
}

/// The same status phrased in lowercase for an accessible sentence.
pub(crate) fn pull_request_words_in_sentence(
    state: crate::sidebar::WorktreePullRequestState,
    holds: Holds,
) -> String {
    if holds.shows(state) {
        format!("{} pull request", state.label_in_sentence())
    } else {
        holds.lapsed_words_in_sentence(Some(state))
    }
}

/// What a card or row is called aloud: its title and its pull request's
/// number, which lead what it draws, then the branch or folder the title
/// didn't name.
fn spoken_label(item: &Item) -> String {
    let mut spoken = vec![title(item).to_owned()];
    if let Some(pull_request) = &item.pull_request {
        spoken.push(format!("#{}", pull_request.number));
    }
    if item.words().is_some() {
        spoken.push(match &item.branch {
            // Two checkouts of one branch differ in their folder alone.
            Some(_) => item.label(),
            None => name(item).to_owned(),
        });
    }
    // A detached checkout named by its folder says so when its glyph speaks
    // of an agent instead.
    if item.branch.is_none()
        && item.worktree.is_some()
        && !matches!(Leading::of(item), Leading::Branch)
        && name(item) != "Detached HEAD"
    {
        spoken.push("detached HEAD".to_owned());
    }
    spoken.join(", ")
}

/// What a card's leading glyph says, and the column it is in: `Draft pull
/// request · In review`. Its tooltip, and part of its accessible name.
fn status_words(item: &Item, holds: Holds) -> String {
    let glyph = match Leading::of(item) {
        Leading::Working => "An agent is working".to_owned(),
        Leading::Waiting(state) => format!("An agent is {}", state.in_sentence()),
        Leading::Background => format!(
            "An agent is {}",
            crate::sidebar::AttentionState::Background.in_sentence()
        ),
        Leading::PullRequest(pull_request) => pull_request_words(
            crate::sidebar::WorktreePullRequestState::from_work(pull_request),
            holds,
        ),
        Leading::Branch if item.branch.is_none() => "Detached worktree".to_owned(),
        Leading::Branch if item.worktree.is_some() => "Worktree".to_owned(),
        Leading::Branch => "Branch".to_owned(),
    };
    format!("{glyph} · {}", item.column.label())
}

fn leading_glyph<'a>(item: &Item, holds: Holds) -> Element<'a, Action> {
    match Leading::of(item) {
        Leading::Working => widget::container(crate::sidebar::attention_mark(
            crate::sidebar::AttentionState::Working,
            12,
        ))
        .center(Length::Fixed(f32::from(design::ROW_ICON_SIZE)))
        .into(),
        Leading::Waiting(state) => crate::sidebar::attention_mark(state, design::ROW_ICON_SIZE),
        Leading::Background => crate::sidebar::attention_mark(
            crate::sidebar::AttentionState::Background,
            design::ROW_ICON_SIZE,
        ),
        Leading::PullRequest(pull_request) => pull_request_glyph(pull_request, holds),
        // A checked-out branch is a worktree, drawn as the sidebar draws it.
        Leading::Branch if item.worktree.is_some() => glyph(Icon::Worktree, design::muted_color),
        Leading::Branch => glyph(Icon::Branch, design::muted_color),
    }
}

/// A pinned card's lock, saying on hover where it is pinned and where its
/// state alone would put it.
fn pinned_mark<'a>(item: &Item) -> Element<'a, Action> {
    crate::interaction::tooltip(
        widget::icon(Icon::Lock.handle()).size(design::COMPACT_ICON_SIZE),
        format!(
            "Pinned to {}; its state says {}",
            item.column.label(),
            item.derived.label()
        ),
    )
}

/// The column a list row names in words. Landed asks to be cleaned up and
/// Stale to be looked at again, so they are said, quietly; the others are
/// the usual states of work under way, which the leading glyph's tooltip
/// and the row's accessible name say.
fn quiet_column(column: Column) -> Option<&'static str> {
    matches!(column, Column::Landed | Column::Stale).then(|| column.label())
}

/// What a card's naming line says on hover, one fact a line: its worktree's
/// folder, its Linear ticket's title, and how far it has gone from its base.
fn details(item: &Item) -> Option<String> {
    let mut lines = Vec::with_capacity(4);
    if item.branch.is_none()
        && let Some(head) = &item.head
    {
        lines.push(format!(
            "Detached HEAD at {}",
            head.oid.get(..7).unwrap_or(&head.oid)
        ));
    }
    if let Some(worktree) = &item.worktree {
        lines.push(crate::ui_controls::display_path(&worktree.path).into_owned());
    }
    if let Some(ticket) = &item.linear
        && let Some(title) = &ticket.title
    {
        lines.push(match &ticket.identifier {
            Some(identifier) => format!("{identifier}: {title}"),
            None => title.clone(),
        });
    }
    if let Some(comparison) = &item.comparison
        && (comparison.ahead > 0 || comparison.behind > 0)
    {
        lines.push(format!(
            "{} ahead of and {} behind {}",
            commits(comparison.ahead),
            commits(comparison.behind),
            comparison.base
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `content` with `tip` on hover, when there is one.
fn with_tip<'a>(content: Element<'a, Action>, tip: Option<String>) -> Element<'a, Action> {
    match tip {
        Some(tip) => crate::interaction::tooltip(content, tip),
        None => content,
    }
}

/// A pull request's state as its leading glyph: open, draft, merged or closed.
pub(crate) fn pull_request_glyph<'a, Message: 'a>(
    pull_request: &crate::work::PullRequest,
    holds: Holds,
) -> Element<'a, Message> {
    crate::ui_controls::pull_request_state_glyph(
        holds.shown(Some(crate::sidebar::WorktreePullRequestState::from_work(
            pull_request,
        ))),
        design::ROW_ICON_SIZE,
    )
}

/// What is true of an open pull request now: its checks and review, as
/// glyphs whose tooltips say the counts and the decision. Its state is its
/// leading glyph's to say.
pub(crate) fn pull_request_badges<'a, Message: 'a>(
    pull_request: &crate::work::PullRequest,
) -> Vec<Element<'a, Message>> {
    if pull_request.state != PullRequestState::Open {
        return Vec::new();
    }
    let size = design::COMPACT_ICON_SIZE;
    pull_request
        .checks
        .and_then(crate::ui_controls::ChecksSummary::of_counts)
        .map(|summary| crate::ui_controls::checks_glyph(&summary, size))
        .into_iter()
        .chain(
            pull_request
                .review
                .map(|review| crate::ui_controls::pull_request_review_glyph(review, size)),
        )
        .collect()
}

fn glyph<'a, Message: 'a>(icon: Icon, tone: Toned) -> Element<'a, Message> {
    sized_glyph(icon, tone, design::ROW_ICON_SIZE)
}

pub(crate) fn sized_glyph<'a, Message: 'a>(
    icon: Icon,
    tone: Toned,
    size: u16,
) -> Element<'a, Message> {
    widget::icon(icon.handle())
        .size(size)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(tone(theme)),
            }
        })))
        .into()
}

/// What the board could not read, for one reason: GitHub's rate limit is
/// the account's, so every project reports the same one at once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem<'a> {
    kind: ProblemKind,
    /// The reason, exactly as reported; for a rate limit, the one that
    /// resets last.
    reason: &'a str,
    /// The projects it affects, in board order; none for the board's own.
    projects: Vec<&'a str>,
    /// Those of them GitHub has not answered for since the daemon started,
    /// whose cards have no pull requests yet.
    unread: Vec<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProblemKind {
    /// Git could not read the projects.
    Unreadable,
    /// GitHub has not answered for any of the projects since the daemon
    /// started, so their cards have no pull requests.
    PullRequestsUnknown,
    /// GitHub's last answer stands for some of them; reading it again
    /// failed.
    PullRequestsStale,
    /// Linear could not be asked about the cards' tickets.
    Tickets,
}

impl ProblemKind {
    fn forge(self) -> bool {
        matches!(self, Self::PullRequestsUnknown | Self::PullRequestsStale)
    }
}

impl Problem<'_> {
    /// What happened, without the reason or the projects.
    fn headline(&self) -> String {
        match (self.kind, self.projects.as_slice()) {
            (ProblemKind::Unreadable, [project]) => format!("{project} could not be read"),
            (ProblemKind::Unreadable, names) => {
                format!("{} could not be read", projects(names.len()))
            }
            (ProblemKind::PullRequestsUnknown, [project]) => {
                format!("Pull requests for {project} could not be read")
            }
            (ProblemKind::PullRequestsStale, [project]) => {
                format!("Pull requests for {project} may be out of date")
            }
            (ProblemKind::PullRequestsUnknown, _) => "Pull requests could not be read".to_owned(),
            (ProblemKind::PullRequestsStale, _) => "Pull requests may be out of date".to_owned(),
            (ProblemKind::Tickets, _) => "Linear tickets could not be looked up".to_owned(),
        }
    }

    /// One line: what happened and why.
    fn summary(&self) -> String {
        format!("{}: {}", self.headline(), self.reason)
    }
}

/// When a rate limit's message says it resets, such as `18:42 UTC`; every
/// project the limit stopped reports it, each as of its own last poll.
fn rate_limit_reset(reason: &str) -> Option<&str> {
    crate::github::polling::RateLimit::reset_named_by(reason)
}

/// Whether the rate limit reset at clock time `a`, such as `00:10 UTC`,
/// comes after the one at `b`. A reset names no date, and every project's is
/// within the hour a quota lasts, so the nearer way around the clock decides,
/// past midnight too.
fn resets_later(a: &str, b: &str) -> bool {
    fn minute(time: &str) -> Option<i32> {
        let (hours, minutes) = time.strip_suffix(" UTC")?.split_once(':')?;
        Some(hours.parse::<i32>().ok()? * 60 + minutes.parse::<i32>().ok()?)
    }
    match (minute(a), minute(b)) {
        (Some(a), Some(b)) => (1..12 * 60).contains(&(a - b).rem_euclid(24 * 60)),
        _ => a > b,
    }
}

/// Whether two failures give the same reason, apart from what identifies one
/// request, such as the ID or the time GitHub names in an error, or the port
/// a connection used.
fn same_reason(a: &str, b: &str) -> bool {
    fn lasting(reason: &str) -> impl Iterator<Item = &str> {
        reason.split_whitespace().map(|word| {
            let identifies = word.len() >= 8
                && !word.contains('/')
                && word.contains(|c: char| c.is_ascii_digit());
            if identifies { "" } else { word }
        })
    }
    a == b || lasting(a).eq(lasting(b))
}

/// What the board could not read about the projects in `scope`, one entry
/// per reason, those affecting the most projects first. A forge reason
/// shared by projects GitHub answered before and projects it never has is
/// one problem: the account's, not theirs. So is a rate limit, whatever
/// reset each project last heard.
fn problems<'a>(board: &'a Board, scope: Option<&std::path::Path>) -> Vec<Problem<'a>> {
    let mut problems: Vec<Problem<'a>> = Vec::new();
    let mut add = |kind: ProblemKind, reason: &'a str, project: Option<&'a str>| {
        let reset = rate_limit_reset(reason);
        let same = |problem: &&mut Problem<'a>| {
            let reason_matches = match (reset, rate_limit_reset(problem.reason)) {
                (Some(_), Some(_)) => true,
                _ => same_reason(problem.reason, reason),
            };
            reason_matches && (problem.kind == kind || (problem.kind.forge() && kind.forge()))
        };
        let problem = match problems.iter_mut().find(same) {
            Some(problem) => {
                // Out of date somewhere says more than unknown everywhere.
                if kind == ProblemKind::PullRequestsStale {
                    problem.kind = kind;
                }
                // The reset still to come.
                if let (Some(reset), Some(current)) = (reset, rate_limit_reset(problem.reason))
                    && resets_later(reset, current)
                {
                    problem.reason = reason;
                }
                problem
            }
            None => {
                problems.push(Problem {
                    kind,
                    reason,
                    projects: Vec::new(),
                    unread: Vec::new(),
                });
                problems.last_mut().expect("just pushed")
            }
        };
        problem.projects.extend(project);
        if kind == ProblemKind::PullRequestsUnknown {
            problem.unread.extend(project);
        }
    };
    for project in board
        .projects
        .iter()
        .filter(|project| scope.is_none_or(|scope| project.repository == scope))
    {
        let name = Some(project.name.as_str());
        if let Some(error) = &project.scan_error {
            add(ProblemKind::Unreadable, error, name);
        }
        match &project.forge {
            Forge::Unavailable { reason } => add(ProblemKind::PullRequestsUnknown, reason, name),
            Forge::Synced {
                error: Some(error), ..
            } => add(ProblemKind::PullRequestsStale, error, name),
            Forge::Pending | Forge::NotGitHub | Forge::Synced { error: None, .. } => {}
        }
    }
    if let Some(reason) = &board.linear_unavailable {
        add(ProblemKind::Tickets, reason, None);
    }
    // Stable: equally wide problems keep the board's order.
    problems.sort_by_key(|problem| std::cmp::Reverse(problem.projects.len()));
    problems
}

/// One problem in the details: what happened, its exact reason, and every
/// project it affects, those with no pull requests yet apart.
fn problem_details<'a>(problem: &Problem<'a>) -> Element<'a, Action> {
    let list = |label: &str, names: &[&str]| -> Element<'a, Action> {
        design::caption(format!("{label}{}", names.join(", ")))
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .into()
    };
    let mut lines: Vec<Element<'a, Action>> = vec![
        widget::row::with_children(vec![
            warning_icon(),
            design::body(problem.headline()).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into(),
        design::caption(problem.reason)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .into(),
    ];
    // A lone project is named by its headline already.
    if problem.projects.len() > 1 {
        let read = problem
            .projects
            .iter()
            .copied()
            .filter(|name| !problem.unread.contains(name))
            .collect::<Vec<_>>();
        if problem.unread.is_empty() || read.is_empty() {
            lines.push(list("", &problem.projects));
        } else {
            lines.push(list("Out of date: ", &read));
            lines.push(list("No pull requests yet: ", &problem.unread));
        }
    }
    widget::column::with_children(lines)
        .spacing(space::XXS)
        .width(Length::Fill)
        .into()
}

fn warning_icon<'a>() -> Element<'a, Action> {
    widget::icon(Icon::Warning.handle())
        .size(design::COMPACT_ICON_SIZE)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
            iced::widget::svg::Style {
                color: Some(design::warning_color(theme)),
            }
        })))
        .into()
}

/// One line of the status, its icon marking it as a problem and its text
/// in `ink`; it fades where the header runs out of room, and its tooltip
/// holds the whole of it.
/// A failure's sentence on one line, its whole text, with any report the
/// sentence keeps beneath it, on hover.
fn notice<'a>(failure: &str, ink: fn(&Theme) -> iced::widget::text::Style) -> Element<'a, Action> {
    let (sentence, _) = design::failure_parts(failure);
    crate::interaction::tooltip(
        widget::row::with_children(vec![
            warning_icon(),
            crate::ui_controls::FadeText::caption(sentence.to_owned())
                .class(cosmic::theme::Text::Custom(ink))
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
        failure.to_owned(),
    )
}

/// A raised card that lifts on hover and stays lifted while its menu is open.
///
/// Keyboard focus rings the card rather than lifting it, so the card the
/// keyboard is on can be told from the one under the pointer and from the
/// one whose menu is open.
pub(crate) fn card_style(selected: bool) -> cosmic::theme::Button {
    fn appearance(
        theme: &Theme,
        focused: bool,
        lifted: bool,
        selected: bool,
    ) -> widget::button::Style {
        let mut fill = design::raised(theme);
        if lifted || selected {
            let on: iced::Color = theme.current_container().on.into();
            fill = design::mix(fill, on, if selected { 0.08 } else { 0.04 });
        }
        crate::ui_controls::focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: design::RADIUS_S.into(),
                border_width: design::BORDER_WIDTH,
                border_color: if selected {
                    design::accent_color(theme)
                } else {
                    design::hairline(theme)
                },
                text_color: Some(theme.current_container().on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    }
    // Noncapturing closures, one class per selection, keep the boxed styles
    // free of allocation for a board of many cards.
    fn class<const SELECTED: bool>() -> cosmic::theme::Button {
        cosmic::theme::Button::Custom {
            active: Box::new(|focused, theme| appearance(theme, focused, false, SELECTED)),
            disabled: Box::new(|theme| appearance(theme, false, false, SELECTED)),
            hovered: Box::new(|focused, theme| appearance(theme, focused, true, SELECTED)),
            pressed: Box::new(|focused, theme| appearance(theme, focused, true, SELECTED)),
        }
    }
    if selected {
        class::<true>()
    } else {
        class::<false>()
    }
}

fn activity_at(item: &Item) -> u64 {
    item.last_activity.map_or(0, |activity| activity.at_unix_ms)
}

pub(crate) fn activity_label(source: ActivitySource) -> &'static str {
    match source {
        ActivitySource::Commit => "Committed",
        ActivitySource::Files => "Edited",
        ActivitySource::Session => "Agent active",
        ActivitySource::Created => "Created",
        ActivitySource::PullRequest => "PR updated",
    }
}

fn projects(count: usize) -> String {
    match count {
        1 => "1 project".to_owned(),
        count => format!("{count} projects"),
    }
}

fn cards(count: usize) -> String {
    match count {
        1 => "1 card".to_owned(),
        count => format!("{count} cards"),
    }
}

fn commits(count: u32) -> String {
    match count {
        1 => "1 commit".to_owned(),
        count => format!("{count} commits"),
    }
}

/// When `at_unix_ms` was, as it reads inside a sentence against a clock
/// read at `now_unix_ms`: `just now`, `5 min ago`, `yesterday at 23:42`,
/// `on Dec 2 at 14:05`; a dash for a time never recorded.
pub fn ago(now_unix_ms: u64, at_unix_ms: u64) -> String {
    match crate::ui_controls::recorded_ms(at_unix_ms) {
        Some(at) => Calendar::at_unix_ms(now_unix_ms).recent(at).in_sentence(),
        None => "—".to_owned(),
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests;
