//! The daemon's board of every worktree, branch and pull request in progress,
//! as this window follows it: whether it is current, what could not be read,
//! and what each piece of work is called.
//!
//! [`crate::candidates_ui`] draws it. The daemon owns the board and pushes
//! each changed one.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length},
    widget,
};

use crate::{
    agent::ActivityState,
    design::{self, space},
    model::{DaemonRun, TerminalId},
    ui_controls::{Close, Holds, Icon},
    work::{
        ActivitySource, Board, Forge, Item, ItemKey, PullRequestState,
        holders::{SendBack, SentBack},
    },
};

/// A semantic color, read from the drawing theme.
pub(crate) type Toned = fn(&Theme) -> iced::Color;

/// The most sessions the agent mark's tooltip lists.
const MARK_SESSIONS: usize = 6;
/// The details of what the board could not read.
const PROBLEMS_WIDTH: f32 = 440.0;
const PROBLEMS_MAX_HEIGHT: f32 = 360.0;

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

    /// The key a list keeps this card's widget state by.
    pub(crate) fn widget_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

/// The control that opens what the board could not read.
pub const PROBLEMS_CONTROL_ID: &str = "work.problems";

/// A revision belongs to one run of the daemon.
#[derive(Debug, Clone)]
pub struct BoardVersion {
    pub daemon: Arc<DaemonRun>,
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

#[derive(Debug, Clone)]
pub enum Action {
    Watched(u64, Watch),
    /// The clock moved: relative times are redrawn.
    Tick,
    /// Reconnects the board watch immediately after a failure.
    Retry,
    /// Opens or closes the details of what the board could not read.
    Problems(bool),
    /// Escape or a Close control closed the open popover: focus goes back
    /// to the control that opened it.
    Dismiss(widget::Id),
    OpenDestination(CardRef, Destination),
    /// Chooses a folder to open as a project, where none is open.
    OpenFolder,
}

impl Action {
    /// Whether this only closes the open details of what the board could not
    /// read.
    pub fn closes_details(&self) -> bool {
        matches!(self, Self::Problems(false) | Self::Dismiss(_))
    }

    /// Whether the action arrives without the user doing anything, so it
    /// must not count as interaction with the window.
    pub fn background(&self) -> bool {
        matches!(self, Self::Watched(..) | Self::Tick)
    }
}

/// What only the application can do with the board's work.
#[derive(Debug, Clone)]
pub enum Effect {
    /// Hand the keyboard back to this control, which opened a popover just
    /// dismissed, as [`crate::ui_controls::return_focus`] does.
    ReturnFocus(widget::Id),
    OpenWorktree {
        project: PathBuf,
        path: PathBuf,
    },
    /// Do with this worktree what its row in the sidebar offers.
    OnWorktree {
        project: PathBuf,
        path: PathBuf,
        command: crate::sidebar::ProjectCommand,
    },
    OpenPullRequest {
        project: PathBuf,
        number: u64,
        url: String,
    },
    OpenUrl(String),
    /// Open this pull request where the person merges it.
    OpenOnGitHub(String),
    OpenFolder,
    FocusSession(TerminalId),
    Copy(String),
}

#[derive(Debug, Default)]
pub struct State {
    /// Monotonic generation for the active board-watch subscription: bumped on
    /// `reset()`, `Retry`, daemon return while disconnected, and computer wake
    /// so stale watch messages from dropped threads are ignored.
    watch_generation: u64,
    /// The board shown: the daemon's, with the newest read of each pull
    /// request.
    board: Option<Arc<Board>>,
    /// The newest the window has seen of each pull request, which the board
    /// shows.
    pull_requests: Arc<crate::pull_request_observations::Observations>,
    /// What became of the problems of each project's pull requests, by
    /// number.
    sent_back: HashMap<PathBuf, HashMap<u64, SendBack>>,
    /// The daemon's last board.
    confirmed: Option<Arc<Board>>,
    version: Option<BoardVersion>,
    /// Why the subscription is down, while it is retried.
    lost: Option<String>,
    /// True while a user-initiated or reconnect watch attempt is in flight
    /// after a loss, so Try again shows "Trying again…" until it answers.
    retrying: bool,
    /// True while the current watch subscription has delivered a live board
    /// and has not detached (focus loss, occlusion or sleep).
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
    /// Whether the details of what the board could not read are open.
    problems_open: bool,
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
    /// Forgets the board when the pane closes, so a reopened pane never
    /// shows a board from before it was closed.
    pub fn reset(&mut self) {
        let pull_requests = std::mem::take(&mut self.pull_requests);
        *self = Self {
            pull_requests,
            watch_generation: self.watch_generation.wrapping_add(1),
            ..Self::default()
        };
    }

    /// The active watch subscription's generation, used as the subscription's
    /// identity and to fence incoming [`Action::Watched`] updates.
    pub fn watch_generation(&self) -> u64 {
        self.watch_generation
    }

    /// Clears transient live/retrying state when the board watch detaches
    /// (e.g., focus loss or occlusion).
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
    /// different run of the daemon than `bound`.
    pub fn reconnect_if_daemon_changed(&mut self, bound: Option<&DaemonRun>) {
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

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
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
                    self.version = Some(version);
                    self.now_unix_ms = board.generated_at_unix_ms.max(now_unix_ms());
                    let local_now = crate::live_read::now_ms();
                    self.local_now_ms = local_now;
                    self.last_read_ms = Some(local_now);
                    // Details that are no longer offered do not reopen by
                    // themselves when they are again.
                    if self.problems_open && problems(&board, None).is_empty() {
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
                self.refresh_board();
                None
            }
            Action::Watched(generation, Watch::SentBack(sent))
                if generation == self.watch_generation =>
            {
                self.sent_back.clear();
                for sent in sent {
                    self.sent_back
                        .entry(sent.project)
                        .or_default()
                        .insert(sent.number, sent.state);
                }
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
                None
            }
            Action::Problems(open) => {
                self.problems_open = open;
                None
            }
            Action::Dismiss(opener) => {
                if !self.problems_open || opener != widget::Id::new(PROBLEMS_CONTROL_ID) {
                    return None;
                }
                self.problems_open = false;
                Some(Effect::ReturnFocus(opener))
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
            Action::OpenFolder => Some(Effect::OpenFolder),
            Action::Watched(..) => None,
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
        self.take_pull_requests(seen);
        self.refresh_board();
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

    /// Works out the board shown from the last one and the pull requests seen.
    fn refresh_board(&mut self) {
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
    }

    fn item(&self, card: &CardRef) -> Option<&Item> {
        self.board
            .as_ref()?
            .items
            .iter()
            .find(|item| card.names(item))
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

    /// What stands in for the work while the daemon hasn't sent it: that it
    /// is being read, or why it can't be.
    pub(crate) fn waiting<'a>(
        &'a self,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        match &self.lost {
            Some(error) => crate::live_read::failed(
                "Candidates are unavailable",
                error,
                self.retry_control(modal_open),
                daemon_health,
            )
            .into(),
            None => reading(),
        }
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
            "the candidates",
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

    /// What became of the problems of the card's pull request, while it is
    /// open.
    pub fn sent_back(&self, item: &Item) -> Option<&SendBack> {
        let pull_request = item
            .pull_request
            .as_ref()
            .filter(|pull_request| pull_request.state == PullRequestState::Open)?;
        self.sent_back.get(&item.project)?.get(&pull_request.number)
    }

    /// Each session on a card by the name it goes by, the most urgent first.
    pub(crate) fn named_sessions<'a>(
        &self,
        item: &'a Item,
    ) -> Vec<(&'a crate::work::Session, String)> {
        let names = self.untitled_session_names(item);
        (urgent_sessions(item).into_iter())
            .map(|session| (session, name_of(&names, session).to_owned()))
            .collect()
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
                let label = name_of(&names, session);
                let state = session_state(session, self.now_unix_ms);
                match session_provider_note(session, label) {
                    Some(provider) => format!("{label} · {provider}: {state}"),
                    None => format!("{label}: {state}"),
                }
            })
            .collect::<Vec<_>>();
        if urgent.len() > MARK_SESSIONS {
            tip.push(format!("and {} more", urgent.len() - MARK_SESSIONS));
        }
        tip.join("\n")
    }
}

/// Clipboard text cannot preserve an invalid branch name's raw bytes.
pub(crate) fn copy_branch(item: &Item) -> Option<&String> {
    if let ItemKey::Branch(identity) = &item.key
        && crate::work::branch_name(identity).to_str().is_none()
    {
        return None;
    }
    item.branch.as_ref()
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
/// permission, an answer or input, then failed or out of usage, then working,
/// then the rest, each kind in the board's order.
pub(crate) fn urgent_sessions(item: &Item) -> Vec<&crate::work::Session> {
    let mut sessions = item.sessions.iter().collect::<Vec<_>>();
    sessions.sort_by_key(|session| {
        std::cmp::Reverse(crate::sidebar::AttentionState::of_standing(session.doing()))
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

/// The provider name to show beside a titled session, when its title does not
/// already read as the provider's name. Untitled sessions already lead with it.
fn session_provider_note(session: &crate::work::Session, label: &str) -> Option<&'static str> {
    session
        .title
        .is_some()
        .then_some(session.provider)
        .flatten()
        .map(crate::agent::Provider::label)
        .filter(|provider| !label.eq_ignore_ascii_case(provider))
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
/// running, or when it runs again. What runs in a terminal without an agent
/// is not known.
fn session_state(session: &crate::work::Session, now: u64) -> Cow<'static, str> {
    if session.provider.is_none() && session.state == ActivityState::Unknown {
        return "No agent seen".into();
    }
    if let Some(known) = session.corrected() {
        return known.words().into();
    }
    match &session.background {
        Some(background) => background.sentence(session.state, now).into(),
        _ => session
            .state
            .words()
            .unwrap_or_else(|| session.doing().words())
            .into(),
    }
}

/// What a pull request's state glyph says inside a sentence: its state, or
/// once no recent read confirms it, what it was and when GitHub last said so.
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

/// A raised card that lifts on hover. Keyboard focus rings it rather than
/// lifting it, so the card the keyboard is on can be told from the one under
/// the pointer.
pub(crate) fn card_style() -> cosmic::theme::Button {
    fn appearance(theme: &Theme, focused: bool, lifted: bool) -> widget::button::Style {
        let mut fill = design::raised(theme);
        if lifted {
            fill = design::mix(fill, theme.current_container().on.into(), 0.04);
        }
        crate::ui_controls::focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: design::RADIUS_S.into(),
                border_width: design::BORDER_WIDTH,
                border_color: design::hairline(theme),
                text_color: Some(theme.current_container().on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    }
    cosmic::theme::Button::Custom {
        active: Box::new(|focused, theme| appearance(theme, focused, false)),
        disabled: Box::new(|theme| appearance(theme, false, false)),
        hovered: Box::new(|focused, theme| appearance(theme, focused, true)),
        pressed: Box::new(|focused, theme| appearance(theme, focused, true)),
    }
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

/// How far a branch has gone from its base, such as `3 commits ahead of main,
/// 1 behind`, or nothing where it is level with it.
pub(crate) fn ahead_and_behind(comparison: &crate::work::Comparison) -> Option<String> {
    let base = &comparison.base;
    match (comparison.ahead, comparison.behind) {
        (0, 0) => None,
        (ahead, 0) => Some(format!("{} ahead of {base}", commits(ahead))),
        (0, behind) => Some(format!("{} behind {base}", commits(behind))),
        (ahead, behind) => Some(format!(
            "{} ahead of {base}, {behind} behind",
            commits(ahead)
        )),
    }
}

fn commits(count: u32) -> String {
    match count {
        1 => "1 commit".to_owned(),
        count => format!("{count} commits"),
    }
}

pub use crate::live_read::ago;

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests;
