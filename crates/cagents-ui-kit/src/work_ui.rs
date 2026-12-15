//! The Work pane: the daemon's board of every worktree and branch in
//! progress, as columns of cards or as one list newest first, for every
//! project or for one.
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
    work::{ActivitySource, Board, Column, Forge, Item, ItemKey, PullRequestState},
};

/// The width of the column of card ages, which fits the longest, `Yesterday`.
const AGE_WIDTH: f32 = 56.0;

/// A semantic color, read from the drawing theme.
type Toned = fn(&Theme) -> iced::Color;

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
    fn of(item: &Item) -> Self {
        Self {
            project: item.project.clone(),
            key: item.key.clone(),
        }
    }

    fn names(&self, item: &Item) -> bool {
        item.project == self.project && item.key == self.key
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Layout {
    /// Columns of cards, one per [`Column`].
    #[default]
    Board,
    /// Every card in one list, newest activity first.
    List,
    /// Every checkout of every open project, to open, create and delete,
    /// which [`crate::worktrees_ui`] draws from the window's own project
    /// model rather than from the daemon's board.
    Worktrees,
    /// The work agents filed for review, which [`crate::candidates_ui`]
    /// draws from the daemon's candidates rather than from its board.
    Candidates,
}

impl Layout {
    /// Whether this is one of the daemon board's own layouts.
    pub fn is_board(self) -> bool {
        !matches!(self, Self::Worktrees | Self::Candidates)
    }
}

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
    Layout(Layout),
    /// Rescans every project and polls GitHub now.
    Refresh,
    Refreshed(uuid::Uuid, Result<(), String>),
    /// The card's main action: its worktree, else its pull request.
    Open(CardRef, Option<Destination>),
    /// Opens a card's actions from its actions control, or closes them.
    Menu(CardRef, bool),
    /// Opens a card's actions from a right click on the card itself.
    CardMenu(CardRef),
    OpenDestination(CardRef, Destination),
    OpenUrl(CardRef, String),
    FocusSession(CardRef, TerminalId),
    Copy(CardRef, String),
    /// Pins a card to a column, or unpins it with `None`.
    Pin(CardRef, Option<Column>),
    Pinned(PinTicket, Result<BoardVersion, String>),
}

impl Action {
    /// Whether the action arrives without the user doing anything, so it
    /// must not count as interaction with the window.
    pub fn background(&self) -> bool {
        matches!(
            self,
            Self::Watched(..) | Self::Tick | Self::Refreshed(..) | Self::Pinned(..)
        )
    }
}

/// What only the application can do for this pane.
#[derive(Debug, Clone)]
pub enum Effect {
    Refresh(uuid::Uuid),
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
    FocusSession(TerminalId),
    Copy(String),
}

#[derive(Debug, Default)]
pub struct State {
    pane: u64,
    /// Whether the window does not offer candidates, so the pane neither
    /// shows them nor switches to them.
    hides_candidates: bool,
    /// The board shown: the daemon's, with the pins not yet confirmed.
    board: Option<Arc<Board>>,
    /// The newest the window has seen of each pull request, which the cards
    /// show.
    pull_requests: Arc<crate::pull_request_observations::Observations>,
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
    scope: Option<PathBuf>,
    scope_menu: bool,
    /// Whether the details of what the board could not read are open.
    problems_open: bool,
    filter: SearchToggle,
    layout: Layout,
    /// The board layout last shown, which the board returns to from
    /// [`Layout::Worktrees`].
    board_layout: Layout,
    menu: Option<CardRef>,
    /// Whether the card's menu opened from a right click on the card,
    /// rather than from its actions control.
    menu_from_card: bool,
    refreshing: Option<uuid::Uuid>,
    pins: HashMap<CardRef, Pin>,
    /// The last refresh or pin that failed.
    error: Option<String>,
    now_unix_ms: u64,
    /// The moment the pull requests' states were last held to (see
    /// [`State::hold_pull_requests`]), and when time alone next changes
    /// which of them still show, while the board is the one it was worked
    /// out for.
    held_at: u64,
    lapses_at: Option<Option<u64>>,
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
        let (layout, board_layout, hides_candidates) =
            (self.layout, self.board_layout, self.hides_candidates);
        let mut pins = std::mem::take(&mut self.pins);
        // Closing the pane retires its presentation. A sent write still
        // owns its card's transport lane until its reply arrives.
        pins.retain(|_, pin| pin.accepted.is_none());
        let pull_requests = std::mem::take(&mut self.pull_requests);
        *self = Self {
            pull_requests,
            pins,
            pane: self.pane + 1,
            scope,
            layout,
            board_layout,
            hides_candidates,
            ..Self::default()
        };
    }

    pub fn pane(&self) -> u64 {
        self.pane
    }

    /// The board shown.
    #[cfg(any(test, feature = "test-support"))]
    pub fn board(&self) -> Option<&Board> {
        self.board.as_deref()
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

    /// Whether the application draws this pane's body in its place.
    pub fn shows_other(&self) -> bool {
        !self.layout.is_board()
    }

    /// Shows the checkouts, or the board in the layout it last had.
    pub fn show(&mut self, worktrees: bool) {
        self.layout = if worktrees {
            Layout::Worktrees
        } else {
            self.board_layout
        };
        self.menu = None;
        self.scope_menu = false;
        self.problems_open = false;
        self.fold_filter_off_board();
    }

    /// An empty filter left open loses its field when the checkouts replace
    /// the board, and with it the blur that would fold it, so fold it here.
    fn fold_filter_off_board(&mut self) {
        if !self.layout.is_board() {
            self.filter.fold();
        }
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Rendered(pane, action) if pane == self.pane && self.layout.is_board() => {
                self.update(*action)
            }
            Action::Watched(
                pane,
                Watch::Board {
                    version,
                    board,
                    first,
                },
            ) if pane == self.pane => {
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
                    self.apply_pins();
                    self.lost = None;
                } else if first {
                    self.lost = None;
                }
                None
            }
            Action::Watched(pane, Watch::Lost(error)) if pane == self.pane => {
                self.lost = Some(error);
                None
            }
            Action::Tick => {
                self.now_unix_ms = now_unix_ms();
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
                self.filter.update(event, FILTER).map(Effect::Focus)
            }
            Action::Layout(Layout::Candidates) if self.hides_candidates => None,
            Action::Layout(layout) => {
                self.layout = layout;
                if layout.is_board() {
                    self.board_layout = layout;
                }
                self.menu = None;
                self.scope_menu = false;
                self.problems_open = false;
                self.fold_filter_off_board();
                None
            }
            Action::Refresh => {
                if self.refreshing.is_some() {
                    return None;
                }
                let operation = uuid::Uuid::new_v4();
                self.refreshing = Some(operation);
                self.error = None;
                Some(Effect::Refresh(operation))
            }
            Action::Refreshed(operation, result) if self.refreshing == Some(operation) => {
                self.refreshing = None;
                if let Err(error) = result {
                    self.error = Some(error);
                }
                None
            }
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
            Action::Rendered(..) | Action::Watched(..) | Action::Refreshed(..) => None,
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
        self.places = places;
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
        self.pull_requests.clone_from(seen);
        self.apply_pins();
    }

    /// Holds each card's pull request state to what the board's reads of
    /// GitHub still vouch for at `now`, by the rule the sidebar and the
    /// chat's links follow, and returns when time alone next changes that.
    pub fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        self.held_at = now;
        if let Some(lapses_at) = self.lapses_at
            && lapses_at.is_none_or(|at| at > now)
        {
            return lapses_at;
        }
        let lapses_at = self.board.as_ref().and_then(|board| {
            board
                .items
                .iter()
                .filter_map(|item| {
                    let state = crate::sidebar::WorktreePullRequestState::from_work(
                        item.pull_request.as_ref()?,
                    );
                    Some(state.holds_until(confirmed_at(board, item)))
                })
                .filter(|&until| until > now && until != u64::MAX)
                .min()
        });
        self.lapses_at = Some(lapses_at);
        lapses_at
    }

    /// What the board's reads of GitHub still vouch for of `item`'s pull
    /// request.
    fn holds(&self, item: &Item) -> Holds {
        let confirmed = self
            .board
            .as_ref()
            .and_then(|board| confirmed_at(board, item));
        Holds::at(self.held_at, confirmed)
    }

    fn apply_pins(&mut self) {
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
        let query = self.filter.query().trim().to_lowercase();
        self.board
            .iter()
            .flat_map(|board| {
                self.order
                    .iter()
                    .filter_map(|index| Some((board.items.get(*index)?, self.search.get(*index)?)))
            })
            .filter(move |(item, _)| {
                self.scope
                    .as_ref()
                    .is_none_or(|scope| item.project == *scope)
            })
            .filter(move |(_, text)| text.contains(query.as_str()))
            .map(|(item, _)| item)
    }

    /// Whether the card filter shows as a field rather than its button:
    /// while the user has it open, and whenever it holds text, so a filter
    /// hiding cards is never out of sight.
    pub fn filter_shown(&self) -> bool {
        self.filter.shown()
    }

    /// The pane. `shortcuts` name the chord that opens the card filter.
    pub fn view<'a>(
        &'a self,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let view: Element<'a, Action> =
            crate::ui_controls::responsive(move |size| self.layout_view(size.width, shortcuts))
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
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let header = self.header(shortcuts);
        let body = match &self.board {
            None => self.waiting(),
            Some(board) if board.projects.is_empty() => placeholder("No Git projects are open")
                .icon(Icon::Branch.handle())
                .detail(
                    "Open a Git project and its worktrees, branches and pull requests appear here.",
                )
                .into(),
            Some(_) => match self.layout {
                Layout::Board => self.board_view(width),
                // The application draws the checkouts in this pane's place.
                Layout::List | Layout::Worktrees | Layout::Candidates => self.list_view(),
            },
        };
        widget::column::with_children(vec![header, design::horizontal_rule(), body])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn waiting(&self) -> Element<'_, Action> {
        match &self.lost {
            Some(error) => placeholder("The Work board is unavailable")
                .icon(Icon::Warning.handle())
                .detail(format!("{error}. Retrying…"))
                .into(),
            None => widget::container(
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
            .into(),
        }
    }

    fn header<'a>(
        &'a self,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let layout = layout_switch(self.layout, !self.hides_candidates);
        let refresh: Element<'_, Action> = if self.refreshing.is_some() {
            crate::interaction::tooltip(
                widget::container(crate::ui_controls::activity_spinner(
                    14.0,
                    design::muted_color,
                ))
                .center(Length::Fixed(design::PRIMARY_CONTROL_SIZE)),
                "Rescanning projects and polling GitHub…",
            )
        } else {
            icon_button(Icon::Refresh, "Rescan projects and poll GitHub")
                .on_press_maybe(self.board.is_some().then_some(Action::Refresh))
                .into()
        };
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
            .push(refresh)
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header = widget::column::with_children(vec![toolbar.into()]).spacing(space::XS);
        if let Some(status) = self.status() {
            header = header.push(status);
        }
        widget::container(header)
            .padding(Padding::from([space::S, space::L]))
            .width(Length::Fill)
            .into()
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
        let board = self.board.as_ref()?;
        // The daemon sends a board only when it changes, so its age says
        // nothing about how current it is; a live subscription is current.
        let mut parts: Vec<Element<'_, Action>> = vec![
            design::caption(cards(self.visible().count()))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        if let Some(error) = &self.lost {
            // The whole board is as of the connection's loss. The word says
            // so in any width; the transport's reason is for the curious.
            parts.push(crate::interaction::tooltip(
                widget::row::with_children(vec![
                    warning_icon(),
                    design::caption("Disconnected, retrying")
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
                error.clone(),
            ));
        }
        if let Some(error) = &self.error {
            // A refresh or a pin the user asked for, which they may retry.
            parts.push(
                widget::container(notice(error.clone(), design::warning_text))
                    .width(Length::FillPortion(1))
                    .into(),
            );
        }
        let problems = problems(board, self.scope.as_deref());
        if let Some(problems) = self.problems_view(problems) {
            parts.push(
                widget::container(problems)
                    .width(Length::FillPortion(2))
                    .into(),
            );
        }
        Some(
            widget::row::with_children(parts)
                .spacing(space::M)
                .align_y(Alignment::Center)
                .into(),
        )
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
            design::heading(column.label()).into(),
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
        let mut lines = vec![
            crate::ui_controls::leading_first_line(
                status_glyph(item, self.holds(item)),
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
        let marks = self.marks(item);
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
        let content = widget::column::with_children(lines).spacing(space::XS);
        let selected = self.menu.as_ref() == Some(&card);
        let button = widget::button::custom(content)
            .name(open_name(item, self.holds(item)))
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

    /// A list row: its pull request's title, or its branch when it has
    /// none, with marks for what may need the user and its agents, then the
    /// number, branch and project that name it. Its folder and how far it
    /// has gone from its base are on hover; its column is said only where
    /// its glyph and age leave it unsaid.
    fn row<'a>(&'a self, item: &'a Item) -> Element<'a, Action> {
        let card = CardRef::of(item);
        let destination = primary_destination(item);
        let mut title = vec![
            status_glyph(item, self.holds(item)),
            crate::ui_controls::FadeText::heading(title(item))
                .width(Length::Fill)
                .into(),
        ];
        title.extend(self.marks(item));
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
        let selected = self.menu.as_ref() == Some(&card);
        let button =
            widget::button::custom(widget::column::with_children(lines).spacing(space::XXS))
                .name(open_name(item, self.holds(item)))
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
    /// number and branch when the title is the pull request's, then its
    /// project and Linear ticket. `#212 · feat/search · atlas · ENG-12`.
    fn names(&self, item: &Item) -> Vec<String> {
        let mut names = Vec::with_capacity(4);
        if let Some(pull_request) = &item.pull_request {
            names.push(format!("#{}", pull_request.number));
            names.extend(item.branch.clone());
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
    fn marks<'a>(&'a self, item: &'a Item) -> Vec<Element<'a, Action>> {
        let size = design::COMPACT_ICON_SIZE;
        let mut marks = Vec::new();
        if let Some(pull_request) = &item.pull_request {
            // The leading glyph gives the state unless an agent's activity
            // has its place; then a small glyph among the marks says it.
            let holds = self.holds(item);
            if !status_glyph_is_pull_request(item) {
                let state = crate::sidebar::WorktreePullRequestState::from_work(pull_request);
                marks.push(crate::interaction::tooltip(
                    crate::ui_controls::pull_request_state_glyph(holds.shown(Some(state)), size),
                    pull_request_words(state, holds),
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
            if holds.shows(crate::sidebar::WorktreePullRequestState::from_work(
                pull_request,
            )) {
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
            session_state(first.state)
        );
        // Every session is a hover away, the most urgent first, within what
        // a tooltip can show.
        let mut tip = urgent
            .iter()
            .take(MARK_SESSIONS)
            .map(|session| {
                format!(
                    "{}: {}",
                    name_of(&names, session),
                    session_state(session.state)
                )
            })
            .collect::<Vec<_>>();
        if urgent.len() > MARK_SESSIONS {
            tip.push(format!("and {} more", urgent.len() - MARK_SESSIONS));
        }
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
            tip.join("\n"),
        ))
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
                let state = session_state(session.state);
                items.push(owned(
                    MenuTarget::Session(session.id),
                    popover_item(
                        icon,
                        label.clone(),
                        state,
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

/// The pane's views: the board's two layouts, the project checkouts and,
/// while the window offers them, the candidates.
pub fn layout_switch<'a>(current: Layout, candidates: bool) -> Element<'a, Action> {
    let mut views = vec![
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
/// What a query is matched against: the branch, project, worktree path,
/// pull request number and title, and Linear ticket, one per line so no
/// match spans two of them.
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
        fields.push(pull_request.title.clone());
    }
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

/// What the card's leading glyph says at a glance: a working agent, else an
/// agent waiting, else the pull request's state, else a branch.
enum Leading<'a> {
    Working,
    /// The most urgent wait among the card's agents.
    Waiting(crate::sidebar::AttentionState),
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
        } else if let Some(pull_request) = &item.pull_request {
            Self::PullRequest(pull_request)
        } else {
            Self::Branch
        }
    }
}

/// What a card is called: its pull request's title, else its branch, else
/// the folder of a linked checkout whose HEAD is detached, which says more
/// about what it is for than that it is detached; the glyph's tooltip and the
/// card's accessible name say that. The primary checkout's folder is the
/// project's own name, so a detached one there is said to be detached.
fn title(item: &Item) -> &str {
    if let Some(pull_request) = &item.pull_request {
        return &pull_request.title;
    }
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
    format!(
        "Open {}, {}",
        spoken_label(item),
        status_words(item, holds).replace(" · ", ", ")
    )
}

/// A card's sessions, the one most in need of the user first: waiting for
/// permission, an answer or input, then working, then the rest, each kind in
/// the board's order.
fn urgent_sessions(item: &Item) -> Vec<&crate::work::Session> {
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

fn session_state(state: ActivityState) -> &'static str {
    crate::sidebar::AttentionState::of_activity(state).map_or("Idle", |state| state.look().label)
}

fn status_glyph<'a>(item: &Item, holds: Holds) -> Element<'a, Action> {
    crate::interaction::tooltip(leading_glyph(item, holds), status_words(item, holds))
}

/// When GitHub last confirmed `item`'s pull request: the latest of its own
/// read and its project's last successful poll, which confirms what it
/// listed even when GitHub said nothing had changed.
fn confirmed_at(board: &Board, item: &Item) -> Option<u64> {
    let read = item.pull_request.as_ref()?.read.map(|read| read.at_unix_ms);
    let synced = board
        .projects
        .iter()
        .find(|project| project.repository == item.project)
        .and_then(|project| match project.forge {
            Forge::Synced { at_unix_ms, .. } => Some(at_unix_ms),
            _ => None,
        });
    read.max(synced)
}

/// What a pull request's state glyph says: its state, or once no recent read
/// confirms it, what it was and when GitHub last said so.
fn pull_request_words(state: crate::sidebar::WorktreePullRequestState, holds: Holds) -> String {
    if holds.shows(state) {
        format!("{} pull request", state.label())
    } else {
        holds.lapsed_words(Some(state))
    }
}

/// What a card or row is called aloud: a pull request's title and number,
/// which lead what it draws, then its branch or folder; otherwise the
/// branch or folder alone.
fn spoken_label(item: &Item) -> String {
    match &item.pull_request {
        Some(pull_request) => format!(
            "{}, #{}, {}",
            pull_request.title,
            pull_request.number,
            item.label()
        ),
        // A detached checkout named by its folder says so when its glyph
        // speaks of an agent instead.
        None if item.branch.is_none()
            && item.worktree.is_some()
            && !matches!(Leading::of(item), Leading::Branch)
            && title(item) != "Detached HEAD" =>
        {
            format!("{}, detached HEAD", title(item))
        }
        None => title(item).to_owned(),
    }
}

/// What a card's leading glyph says, and the column it is in: `Draft pull
/// request · In review`. Its tooltip, and part of its accessible name.
fn status_words(item: &Item, holds: Holds) -> String {
    let glyph = match Leading::of(item) {
        Leading::Working => "An agent is working".to_owned(),
        Leading::Waiting(state) => format!("An agent is {}", state.in_sentence()),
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

fn sized_glyph<'a, Message: 'a>(icon: Icon, tone: Toned, size: u16) -> Element<'a, Message> {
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
fn notice<'a>(text: String, ink: fn(&Theme) -> iced::widget::text::Style) -> Element<'a, Action> {
    crate::interaction::tooltip(
        widget::row::with_children(vec![
            warning_icon(),
            crate::ui_controls::FadeText::caption(text.clone())
                .class(cosmic::theme::Text::Custom(ink))
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
        text,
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

fn activity_label(source: ActivitySource) -> &'static str {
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
mod tests {
    use super::*;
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
                assert_eq!(focused.outline_color, design::accent_color(&theme));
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
                // An open menu's accent border stays under the ring.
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
            daemon: Arc::new(HostSessionProof {
                host_session_id: crate::model::HostSessionId::from("board-test"),
                boot_id: crate::model::BootId::from("board-test"),
                host_incarnation: crate::model::HostIncarnation::from("board-test"),
            }),
            revision,
        }
    }

    fn watched(state: &mut State, revision: u64, board: Arc<Board>) {
        state.update(Action::Watched(
            state.pane(),
            Watch::Board {
                version: version(revision),
                board,
                first: false,
            },
        ));
    }

    fn connected(state: &mut State, revision: u64, board: Arc<Board>) {
        state.update(Action::Watched(
            state.pane(),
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
            state.pane(),
            Watch::Lost("the daemon closed the socket".into()),
        ));
        let Some(Effect::Refresh(operation)) = state.update(Action::Refresh) else {
            panic!("refresh")
        };
        state.update(Action::Refreshed(
            operation,
            Err("GitHub did not answer the refresh".into()),
        ));
        let laid_out = laid_out(state.status().unwrap(), 400.0);
        let bounds = |wanted: &str| {
            laid_out
                .iter()
                .find(|(text, _)| text == wanted)
                .unwrap_or_else(|| panic!("{wanted} is drawn: {laid_out:?}"))
                .1
        };
        for fixed in ["16 cards", "Disconnected, retrying", "· 16 projects"] {
            let fixed = bounds(fixed);
            assert!(
                fixed.width > 0.0 && fixed.x + fixed.width <= 400.0,
                "{fixed:?} in {laid_out:?}"
            );
        }
        // The summary fades in what is left, and the error beside it too.
        let summary = bounds(&format!("Pull requests may be out of date: {RATE_LIMIT}"));
        assert!(summary.width > 0.0, "{laid_out:?}");
        assert!(bounds("GitHub did not answer the refresh").width > 0.0);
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
        Arc::make_mut(&mut restarted.daemon).host_incarnation = "new daemon".into();
        state.update(Action::Watched(
            state.pane(),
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

    /// Each focusable control the header lays out `width` wide, by id.
    fn header_controls(state: &State, width: f32) -> HashMap<String, iced::Rectangle> {
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        crate::ui_controls::accessibility_probe::focusable_bounds(
            state.header(&shortcuts),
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
        let names = crate::ui_controls::accessibility_probe::assert_controls_whole(
            || state.header(&shortcuts),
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
        state.update(Action::Pinned(
            ticket,
            Err("the Work board store is unavailable".into()),
        ));
        let shown = state.item(&card).unwrap();
        assert_eq!((shown.column, shown.pinned), (Column::InProgress, false));
        assert!(state.error.is_some());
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

        state.update(Action::Pinned(ticket, Err("Permission denied".into())));
        let shown = state.item(&card).unwrap();
        assert_eq!(
            (shown.column, shown.pinned, shown.derived),
            (Column::Stale, true, Column::InProgress)
        );
        assert!(Arc::ptr_eq(state.confirmed.as_ref().unwrap(), &confirmed));
        assert!(Arc::ptr_eq(state.board.as_ref().unwrap(), &confirmed));
        assert!(state.error.is_some());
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
        assert!(state.error.is_none());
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
        assert!(state.error.is_none());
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
        let Some(Effect::Refresh(refresh)) = state.update(Action::Refresh) else {
            panic!("refresh")
        };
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
        let Some(Effect::Refresh(current)) = state.update(Action::Refresh) else {
            panic!("new refresh")
        };
        state.update(Action::Watched(
            pane,
            Watch::Board {
                version: version(100),
                board: original,
                first: true,
            },
        ));
        state.update(Action::Refreshed(refresh, Err("old refresh".into())));
        state.update(Action::Rendered(
            pane,
            Box::new(Action::Scope(Some(other.project.clone()))),
        ));
        state.update(Action::Scope(Some(card.project)));
        assert_eq!(state.refreshing, Some(current));
        assert!(state.scope.is_none());
        assert!(state.error.is_none());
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
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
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
                == "Open Add the Android app, #1089, feat/android, Open pull request, In review"),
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
        }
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
                .any(|name| name == "Open pr-207-review, Detached worktree, In progress"),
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
        // With an agent at work its glyph says so, and its name still says
        // it is detached.
        card.sessions = vec![session(
            1,
            Some(crate::agent::Provider::Claude),
            ActivityState::Working,
        )];
        assert_eq!(
            open_name(&card, Holds::default()),
            "Open pr-207-review, detached HEAD, An agent is working, In progress"
        );
        card.sessions.clear();
        // The primary checkout's folder is the project's name, which would
        // read as the project rather than a detached checkout.
        card.worktree.as_mut().unwrap().primary = true;
        assert_eq!(title(&card), "Detached HEAD");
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
        assert!(open_name(&card, holds).contains("Open pull request"));
        let (_, marks) = card_words(&state, &card);
        assert!(
            marks.iter().any(|said| said.contains("Checks")),
            "{marks:?}"
        );

        assert_eq!(state.hold_pull_requests(lapse), None);
        let holds = state.holds(&card);
        assert!(!holds.shows(WorktreePullRequestState::Open));
        let name = open_name(&card, holds);
        assert!(name.contains("Open as of "), "{name}");
        let (_, marks) = card_words(&state, &card);
        assert!(
            !marks.iter().any(|said| said.contains("Checks")),
            "{marks:?}"
        );
    }

    /// Several agents are one mark with their count, as a channel's are in
    /// the sidebar. Pressing it focuses the one most in need of the user,
    /// whose state the card's glyph says, and the menu focuses any of them.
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
        assert!(
            status_words(&card, Holds::default())
                .starts_with("An agent is waiting for your permission")
        );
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
                .filter(|name| name
                    .starts_with("Focus Run the tests, Waiting for your permission; Claude"))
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
                            session.title =
                                (n % 2 == 0).then(|| format!("Review change {index}.{n}"));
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
                    let mut ui = UserInterface::build(
                        state.view(&shortcuts),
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

                let view = state.view(&shortcuts);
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
        let mut ui = UserInterface::build(
            state.view(&shortcuts),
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
}
