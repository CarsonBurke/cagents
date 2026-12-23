//! The Work pane's Agents view: every agent once, grouped by whether it
//! needs the person, stopped before finishing, is working or is done.
//!
//! The daemon's session listing says how each agent stands, and its record of
//! them what each was last asked and last said; the window adds the names its
//! panes were given and what is still unread. [`list`] works
//! out the rows when either changes, and [`rows`] draws the ones in view.

mod list;
mod rows;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use list::{Agents, Item, Known};
pub use list::{Chat, Pane, PullRequest, Window, limit_fact, out_of_usage};

use crate::{
    agent_execution::directory::Sessions,
    chat::latest::{self, Latest, Mark},
    design::{self, space},
    live_read::{LiveRead, Ticket},
    model::TerminalId,
    ui_controls::{
        Icon, placeholder,
        search_toggle::{Event as SearchEvent, Ids as SearchIds, SearchToggle},
    },
    work_ui::Layout,
};

/// The search button the filter opens from, and returns to.
pub const FILTER_TOGGLE_ID: &str = "agents.filter.toggle";
/// The filter's field, while it is open.
pub const FILTER_ID: &str = "agents.filter";
/// The scrolled list of agents, which the keyboard walks.
pub const LIST_ID: &str = "agents.list";
/// How often the live session directory is read while the view is on
/// screen.
pub const POLL: std::time::Duration = std::time::Duration::from_secs(3);

const FILTER: SearchIds = SearchIds {
    button: FILTER_TOGGLE_ID,
    field: FILTER_ID,
};

/// What the daemon says of its agents, read at once.
#[derive(Debug, Clone)]
pub struct Read {
    pub sessions: Sessions,
    /// The exchanges that changed since the last read. None from a daemon
    /// that keeps none.
    pub latest: Option<latest::Reply>,
    pub now_ms: u64,
}

impl Read {
    pub fn of(sessions: Sessions, now_ms: u64) -> Self {
        Self {
            sessions,
            latest: None,
            now_ms,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Open the Work pane on the Agents view.
    Open,
    /// A daemon session-directory read completed for the given request ticket.
    Loaded {
        ticket: Ticket,
        result: Result<Box<Read>, String>,
    },
    /// Try again: reads the directory now, unless a read is in flight.
    Refresh,
    /// The schedule: reads the directory when a read is due.
    Due,
    /// Search toggle or query changed.
    Filter(SearchEvent),
    /// Text typed while no field had the keyboard, which searches for it.
    Type(String),
    /// Move this many rows down the list, or up, starting from the row the
    /// key was pressed on. Tab moves focus without telling the view, so that
    /// is not always the row the arrows last left.
    Step {
        from: Option<Spot>,
        by: isize,
    },
    /// Open the row the keyboard is on.
    OpenCurrent,
    /// Show or hide the helpers of the row the keyboard is on.
    ShowHelpers {
        from: Option<Spot>,
        open: bool,
    },
    ToggleHelpers(TerminalId),
    /// Show or hide the older rows of Done.
    ToggleOlder,
    /// Open this session's chat or terminal.
    FocusSession(TerminalId),
    /// Switch the Work pane to another layout.
    Layout(Layout),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Open,
    Focus(widget::Id),
    Layout(Layout),
    Fetch(Ticket),
    FocusSession(TerminalId),
}

/// A line the keyboard can be on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    Agent(TerminalId),
    Older,
}

fn row_id(spot: Spot) -> widget::Id {
    crate::ui_controls::listbox::option_id(match spot {
        Spot::Agent(id) => format!("agents.row.{id}"),
        Spot::Older => "agents.older".to_owned(),
    })
}

/// The key `event` presses, unless a modifier makes it a shortcut.
fn plain_key(event: &iced::keyboard::Event) -> Option<iced::keyboard::Key<&str>> {
    match event {
        iced::keyboard::Event::KeyPressed { key, modifiers, .. }
            if !(modifiers.control() || modifiers.alt() || modifiers.logo()) =>
        {
            Some(key.as_ref())
        }
        _ => None,
    }
}

/// What an arrow key does on the row `from`: Up and Down move through the
/// list, Right and Left show and hide the row's helpers.
fn arrow_key(event: &iced::keyboard::Event, from: Option<Spot>) -> Option<Action> {
    use iced::keyboard::{Key, key::Named};
    match plain_key(event)? {
        Key::Named(Named::ArrowDown) => Some(Action::Step { from, by: 1 }),
        Key::Named(Named::ArrowUp) => Some(Action::Step { from, by: -1 }),
        Key::Named(Named::ArrowRight) => Some(Action::ShowHelpers { from, open: true }),
        Key::Named(Named::ArrowLeft) => Some(Action::ShowHelpers { from, open: false }),
        _ => None,
    }
}

#[derive(Debug)]
struct DirectoryRead(LiveRead);

impl Default for DirectoryRead {
    fn default() -> Self {
        Self(LiveRead::new(POLL))
    }
}

#[derive(Debug, Default)]
pub struct State {
    directory: Option<Sessions>,
    /// What each agent was last asked and last said, as far as `mark`.
    latest: HashMap<TerminalId, Latest>,
    mark: Option<Mark>,
    window: Window,
    /// The pull requests of the checkouts agents may work in, as of this
    /// revision of the window's projects.
    pull_requests: HashMap<PathBuf, PullRequest>,
    projects: Option<u64>,
    now_ms: u64,
    /// The directory's read: in flight, when it last succeeded, and why it
    /// last failed while the directory shown is what was read before.
    read: DirectoryRead,
    filter: SearchToggle,
    hides_candidates: bool,
    /// The agents whose helpers are listed beneath them.
    helpers_open: HashSet<TerminalId>,
    older_open: bool,
    /// Counts the changes to the search, each of which shows the list from
    /// its top.
    searches: u64,
    cursor: Option<Spot>,
    /// Where among the stops the cursor's row is, or was last listed.
    cursor_at: usize,
    agents: Agents,
    items: Vec<Item>,
    /// The lines the keyboard stops at, by their place in `items`.
    stops: Vec<(usize, Spot)>,
    /// How often the agents were worked out again, for tests: never while
    /// drawing, or for a read that changed nothing.
    #[cfg(test)]
    builds: u64,
}

impl State {
    pub fn offers_candidates(&self) -> bool {
        !self.hides_candidates
    }

    pub fn offer_candidates(&mut self, offered: bool) {
        self.hides_candidates = !offered;
    }

    pub fn fold_filter(&mut self) {
        self.filter.fold();
    }

    /// Takes what the window knows: a pane was named, or its news was read.
    pub fn set_window(&mut self, window: Window) {
        if self.window != window {
            self.window = window;
            self.rebuild();
        }
    }

    /// Takes the pull request each checkout's branch heads. They are read out
    /// again only for another `revision` of the window's projects.
    pub fn set_pull_requests(
        &mut self,
        revision: u64,
        read: impl FnOnce() -> HashMap<PathBuf, PullRequest>,
    ) {
        if self.projects.replace(revision) == Some(revision) {
            return;
        }
        let pull_requests = read();
        if self.pull_requests != pull_requests {
            self.pull_requests = pull_requests;
            self.rebuild();
        }
    }

    /// Starts a read unless one is in flight: the view came on screen.
    pub fn begin_fetch(&mut self) -> Option<Ticket> {
        self.read.0.start()
    }

    /// Starts a read when one is due and none is in flight: the view came
    /// back in front of the reader, or its schedule.
    pub fn freshen(&mut self) -> Option<Ticket> {
        self.read.0.freshen(std::time::Instant::now())
    }

    /// Owes the directory a read regardless of age: the daemon answers
    /// again after an outage, or the computer woke.
    pub fn owe(&mut self) {
        self.read.0.owe(std::time::Instant::now());
    }

    /// When the next read falls due, while none is in flight.
    pub fn due_at(&self) -> Option<std::time::Instant> {
        self.read.0.next()
    }

    /// Forgets what was read when the view goes; an answer to a read from
    /// before is dropped.
    pub fn reset(&mut self) {
        self.directory = None;
        self.latest = HashMap::new();
        self.mark = None;
        self.window = Window::default();
        self.helpers_open = HashSet::new();
        self.older_open = false;
        self.cursor = None;
        self.rebuild();
        self.read.0.forget();
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Open => Some(Effect::Open),
            Action::Loaded { ticket, result } => {
                // A failure keeps the directory shown and says so.
                if let Some(loaded) = self
                    .read
                    .0
                    .finish(ticket, std::time::Instant::now(), result)
                {
                    self.take(*loaded);
                }
                None
            }
            Action::Refresh => self.read.0.retry().map(Effect::Fetch),
            Action::Due => self.freshen().map(Effect::Fetch),
            // Enter in the field opens the first agent found, wherever the
            // keyboard was in the list before.
            Action::Filter(SearchEvent::Submit) => self
                .agents
                .first(&self.items, self.filter.query())
                .map(|session| {
                    self.cursor = Some(Spot::Agent(session));
                    Effect::FocusSession(session)
                }),
            Action::Filter(event) => {
                let before = self.filter.query().to_owned();
                let focus = self.filter.update(event, FILTER).map(Effect::Focus);
                if self.filter.query() != before {
                    self.searched();
                }
                focus
            }
            Action::Type(text) => {
                let focus = self.filter.update(SearchEvent::Open, FILTER);
                let query = format!("{}{text}", self.filter.query());
                self.filter.update(SearchEvent::Input(query), FILTER);
                self.searched();
                focus.map(Effect::Focus)
            }
            Action::Step { from, by } => {
                self.cursor = from.or(self.cursor);
                self.step(by)
            }
            Action::OpenCurrent => {
                self.place()?;
                match self.cursor? {
                    Spot::Agent(session) => Some(Effect::FocusSession(session)),
                    Spot::Older => self.update(Action::ToggleOlder),
                }
            }
            Action::ShowHelpers { from, open } => {
                self.cursor = from.or(self.cursor);
                self.show_helpers(open)
            }
            Action::ToggleHelpers(session) => {
                if !self.helpers_open.remove(&session) {
                    self.helpers_open.insert(session);
                }
                // The keyboard may have been on one of the helpers.
                self.cursor = Some(Spot::Agent(session));
                self.lay_out();
                None
            }
            Action::ToggleOlder => {
                self.older_open = !self.older_open;
                self.cursor = Some(Spot::Older);
                self.lay_out();
                None
            }
            Action::FocusSession(session) => {
                self.cursor = Some(Spot::Agent(session));
                Some(Effect::FocusSession(session))
            }
            Action::Layout(layout) => Some(Effect::Layout(layout)),
        }
    }

    /// The key the view answers while it has the keyboard and nothing in it
    /// took the key: the arrows move through the list as on a row, Enter
    /// opens the row they left, Escape clears the search, and anything typed
    /// searches.
    pub fn key(&self, event: &iced::keyboard::Event) -> Option<Action> {
        use iced::keyboard::{Key, key::Named};
        match plain_key(event)? {
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            Key::Named(Named::Escape) => self
                .filter
                .shown()
                .then_some(Action::Filter(SearchEvent::Close)),
            _ => arrow_key(event, None).or_else(|| {
                crate::interaction::typed_text(event).map(|text| Action::Type(text.to_owned()))
            }),
        }
    }

    fn take(&mut self, read: Read) {
        self.now_ms = read.now_ms;
        let mut changed = self.learn(read.latest);
        if self.directory.as_ref() != Some(&read.sessions) {
            self.directory = Some(read.sessions);
            changed = true;
        }
        if changed {
            self.rebuild();
        }
    }

    /// Takes the exchanges that changed. Whether any did.
    fn learn(&mut self, reply: Option<latest::Reply>) -> bool {
        // A daemon that keeps none replied: what another one said of its
        // agents says nothing of this one's.
        let Some(reply) = reply else {
            self.mark = None;
            return !std::mem::take(&mut self.latest).is_empty();
        };
        self.mark = Some(reply.mark);
        let told = reply
            .chats
            .into_iter()
            .map(|chat| (chat.session, chat.latest));
        if reply.all {
            let latest = told.collect();
            let changed = self.latest != latest;
            self.latest = latest;
            changed
        } else {
            let before = told.len();
            self.latest.extend(told);
            before > 0
        }
    }

    /// How far the exchanges have been read, to ask only for what changed.
    pub fn mark(&self) -> Option<Mark> {
        self.mark
    }

    /// Works out the agents again.
    fn rebuild(&mut self) {
        #[cfg(test)]
        {
            self.builds += 1;
        }
        self.agents = match &self.directory {
            Some(directory) => Agents::new(
                directory,
                &Known {
                    window: &self.window,
                    pull_requests: &self.pull_requests,
                    latest: &self.latest,
                    now_ms: self.now_ms,
                },
            ),
            None => Agents::default(),
        };
        self.lay_out();
    }

    /// The search changed. The list goes back to its top, and the arrows start
    /// from the first thing it finds, wherever they were before.
    fn searched(&mut self) {
        self.searches += 1;
        if !self.filter.query().trim().is_empty() {
            self.cursor = None;
        }
        self.lay_out();
    }

    /// Lays the list out again for what is searched and what is open.
    fn lay_out(&mut self) {
        self.cursor_at = self.place().unwrap_or(self.cursor_at);
        self.items = self
            .agents
            .items(self.filter.query(), &self.helpers_open, self.older_open);
        self.stops = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| Some((index, self.spot(item)?)))
            .collect();
    }

    /// Where the keyboard is on `item`, unless it is a heading.
    fn spot(&self, item: &Item) -> Option<Spot> {
        match item {
            Item::Heading { .. } => None,
            Item::Agent { row, .. } | Item::Helper { row } => {
                Some(Spot::Agent(self.agents.rows[*row].id))
            }
            Item::Older { .. } => Some(Spot::Older),
        }
    }

    /// The keyboard's place among the lines it stops at, while its row is
    /// listed.
    fn place(&self) -> Option<usize> {
        let cursor = self.cursor?;
        self.stops.iter().position(|(_, spot)| *spot == cursor)
    }

    /// Shows or hides what folds into the keyboard's row. On a helper, hiding
    /// goes to the agent it is listed beneath.
    fn show_helpers(&mut self, open: bool) -> Option<Effect> {
        let (at, _) = self.stops[self.place()?];
        match self.items[at] {
            Item::Agent { row, helpers, .. } if helpers > 0 => {
                let session = self.agents.rows[row].id;
                if open {
                    self.helpers_open.insert(session);
                } else {
                    self.helpers_open.remove(&session);
                }
            }
            Item::Helper { .. } if !open => {
                let parent = self.items[..at]
                    .iter()
                    .rposition(|item| matches!(item, Item::Agent { .. }))?;
                let spot = self.spot(&self.items[parent])?;
                self.cursor = Some(spot);
                return Some(Effect::Focus(row_id(spot)));
            }
            Item::Older { .. } => self.older_open = open,
            Item::Agent { .. } | Item::Helper { .. } | Item::Heading { .. } => return None,
        }
        self.lay_out();
        None
    }

    fn step(&mut self, step: isize) -> Option<Effect> {
        let last = self.stops.len().checked_sub(1)?;
        let next = match (self.place(), self.cursor) {
            (Some(place), _) => place.saturating_add_signed(step),
            // Its row has gone, and the one below has taken its place.
            (None, Some(_)) => self
                .cursor_at
                .saturating_add_signed(step - (step > 0) as isize),
            (None, None) => 0,
        };
        let (_, spot) = self.stops[next.min(last)];
        self.cursor = Some(spot);
        Some(Effect::Focus(row_id(spot)))
    }

    /// Whether a directory read is currently in flight.
    pub fn reading(&self) -> bool {
        self.read.0.reading()
    }

    /// The ticket of the in-flight directory read, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reading_ticket(&self) -> Option<Ticket> {
        self.read.0.in_flight()
    }

    /// Whether a directory read is owed regardless of age, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn owed(&self) -> bool {
        self.read.0.owed()
    }

    /// Makes the directory read `by` older than it is, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn age(&mut self, by: std::time::Duration) {
        self.read.0.age(by);
    }

    pub fn view<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        widget::column::with_children(vec![
            self.header(modal_open, shortcuts),
            design::horizontal_rule(),
            self.body(modal_open, daemon_health),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn header<'a>(
        &'a self,
        modal_open: bool,
        shortcuts: &'a crate::settings::KeyboardShortcuts,
    ) -> Element<'a, Action> {
        let filter = self.filter.view(
            FILTER,
            "Search agents",
            !modal_open,
            shortcuts,
            Action::Filter,
        );
        let layouts =
            crate::work_ui::layout_switch(Layout::Agents, self.offers_candidates()).map(|action| {
                match action {
                    crate::work_ui::Action::Layout(layout) => Action::Layout(layout),
                    _ => Action::Layout(Layout::Agents),
                }
            });
        widget::container(
            widget::row::with_children(vec![design::title("Agents").into(), filter, layouts])
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding(Padding::from([space::S, space::L]))
        .width(Length::Fill)
        .into()
    }

    fn body<'a>(
        &'a self,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        if self.directory.is_none() {
            return match self.read.0.error() {
                Some(error) => crate::live_read::failed(
                    "Agents couldn’t be read",
                    error,
                    self.retry(modal_open),
                    daemon_health,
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
        let list: Element<'a, Action> = if self.agents.rows.is_empty() {
            // An agent whose process has ended is not listed, so there may
            // well have been some.
            placeholder("No agents running")
                .icon(Icon::Agent.handle())
                .detail("Start one and it shows here. The ones that need you come first.")
                .into()
        } else if self.items.is_empty() {
            placeholder("No agents match")
                .icon(Icon::Search.handle())
                .detail(format!(
                    "None listed here has “{}” in its title, text or project.",
                    self.filter.query().trim()
                ))
                .into()
        } else {
            crate::ui_controls::responsive(move |size| self.list(size.width, !modal_open)).into()
        };
        match self.read.0.stale() {
            Some(error) => widget::column::with_children(vec![
                widget::container(crate::live_read::stale_notice(
                    "the agents",
                    self.read.0.read_ms(),
                    crate::live_read::now_ms(),
                    error,
                    self.retry(modal_open),
                    daemon_health,
                ))
                .padding([space::S, space::L])
                .width(Length::Fill)
                .into(),
                list,
            ])
            .into(),
            None => list,
        }
    }

    fn list(&self, width: f32, enabled: bool) -> Element<'_, Action> {
        let rows = rows::Rows {
            state: self,
            room: rows::Room::of(width),
            enabled,
        };
        let keys = self.items.iter().map(|item| self.key_of(item)).collect();
        let kept = self
            .place()
            .map(|place| self.key_of(&self.items[self.stops[place].0]));
        // The rows are the options of a list box, which the keyboard moves
        // focus through; only those near view are built, so each says where
        // it is among them all.
        let list = crate::ui_controls::listbox::listbox(
            crate::ui_controls::culled_column(keys, move |index| rows.line(index))
                .estimate(rows::ROW)
                .keep_built(kept)
                .restart_on(self.searches),
            crate::ui_controls::listbox::option_id("agents.list.options"),
            "Agents",
        );
        // A row the keyboard moves to scrolls into view as it takes focus.
        crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
            crate::ui_controls::keep_in_place(
                widget::scrollable(
                    widget::container(list).padding(design::list::scroll_padding(space::S)),
                )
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

    /// A line's identity from one frame to the next, however the list is
    /// reordered.
    fn key_of(&self, item: &Item) -> u64 {
        match item {
            Item::Heading { group, .. } => *group as u64,
            Item::Older { .. } => u64::from(u8::MAX),
            Item::Agent { row, .. } | Item::Helper { row } => {
                let (high, low) = self.agents.rows[*row].id.as_uuid().as_u64_pair();
                high ^ low.rotate_left(17)
            }
        }
    }

    /// Try again, while no read is in flight and no dialog is open.
    fn retry(&self, modal_open: bool) -> crate::live_read::Retry<Action> {
        crate::live_read::Retry::of(&self.read.0, (!modal_open).then_some(Action::Refresh))
    }
}
