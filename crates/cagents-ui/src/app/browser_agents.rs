//! Browser panes that agent sessions open: whose profile each page runs in,
//! the indicator in its toolbar, and handing it between the agent and the
//! person. See [`crate::browser_agent`] for the rules the daemon keeps.
//!
//! The daemon inserts an agent's pane into its session's view and records
//! its owner in the same transaction, so the edge that brings the pane also
//! brings [`WorkspaceModel::browser_agents`]. A window can still hold the
//! pane first: a receipt for its own edit of the same view, or a view the
//! observer read ahead of its edges, carries the view as it now is, and the
//! edge with the owner arrives after it. So a pane loads only once the
//! window's owners are at least as new as the view that showed it; until
//! then it waits, and never opens in the person's profile on a guess. If a
//! pane that runs in the person's profile turns out to be an agent's
//! anyway, it is closed and opened again in the agent's.
//!
//! A window that starts without the daemon has no owners at all. The panes
//! it knew for certain to be the person's open at once in the person's
//! profile, and those it knew to be an agent's in its lineage's: see
//! [`owners`]. The rest wait, and a pane that has waited [`OWNERS_OVERDUE`]
//! says it is waiting for the daemon, and offers to open blank.
//!
//! A page an agent opened never loads with the person's sign-ins on the
//! window's say alone: a copy of one, or one reopened after it closed, is
//! the person's new pane, which opens blank with the agent's address in its
//! address bar until the person goes there.

use super::*;
#[cfg(feature = "integrated-browser")]
mod owners;
#[cfg(feature = "integrated-browser")]
use crate::browser::DocumentArrival;
#[cfg(any(test, feature = "integrated-browser"))]
use crate::{
    agent_execution::Lineage,
    workspace_model::{WorkspaceModel, views::Scope},
};
use crate::{
    browser_agent::{BrowserAgent, BrowserControl, Request},
    model::BrowserId,
};

/// A load the person asked for from a page warning of its agent's code: how
/// its document will arrive, and which history entry it will occupy once it
/// commits (whether the engine published that entry ahead of commit or not).
#[cfg(feature = "integrated-browser")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingLoad {
    arrival: DocumentArrival,
    entry: usize,
}

/// What the window knows of the agent browser panes.
#[derive(Default)]
pub(super) struct State {
    /// The sequence through which the window's list of agent panes is
    /// complete: that of the last complete model it installed, or the last
    /// edge its observer delivered after it, whichever is later. Edges
    /// arrive in order and each carries the list when it changes it. `None`
    /// before the window has a model from this registry.
    #[cfg_attr(
        not(feature = "integrated-browser"),
        allow(
            dead_code,
            reason = "without the integrated browser no page loads, so nothing asks whose one is"
        )
    )]
    through: Option<u64>,
    /// The list as this window last applied it.
    seen: Vec<BrowserAgent>,
    /// Each agent pane's tab title.
    labels: HashMap<BrowserId, String>,
    /// Browser panes waiting to learn whose they are before they load, and
    /// since when.
    #[cfg(feature = "integrated-browser")]
    waiting: HashMap<CardId, Instant>,
    /// A pane started waiting since the last deadline was set.
    #[cfg(feature = "integrated-browser")]
    wait_started: bool,
    /// Hand-overs this window asked for that the model doesn't show yet.
    requested: HashMap<BrowserId, BrowserControl>,
    /// Agent panes whose take-over failed. Pressing in one again no longer
    /// asks, so a refusal that lasts doesn't repeat with every key; its
    /// button still does. Cleared when the pane's control changes.
    #[cfg(feature = "integrated-browser")]
    refused: HashSet<BrowserId>,
    /// The notice under a browser pane's toolbar, while one shows.
    #[cfg(feature = "integrated-browser")]
    notices: HashMap<BrowserId, Notice>,
    /// The last notice's number, which tells a notice's expiry from a later
    /// one's.
    #[cfg(feature = "integrated-browser")]
    last_notice: u64,
    /// Agent pages the window saw leave their agent's control, to the
    /// person or by the agent ending, and that haven't loaded a new document
    /// the person asked for since: code the agent ran in one may still run
    /// there. Each holds how the document the person last asked for, by a
    /// reload or an address, will arrive and which entry it takes, which ends
    /// that code.
    #[cfg(feature = "integrated-browser")]
    lingering: HashMap<BrowserId, Option<PendingLoad>>,
    /// Pages taken from their agent that no longer warn: the span of their
    /// history, first and last entry, that the person loaded since. Going
    /// back or forward outside it may bring back a document the agent's code
    /// still runs in, from the browser's cache, so the page warns again.
    #[cfg(feature = "integrated-browser")]
    clean: HashMap<BrowserId, (usize, usize)>,
    /// A typed address the person asked for on a clean page whose entry is
    /// already reserved in [`Self::clean`]: `(entry, prev_last)` so the
    /// engine's optimistic history update ahead of commit doesn't mistake it
    /// for stepping forward onto an agent entry, its `DocumentStarted(Typed)`
    /// doesn't double-count the entry, and stopping it restores `prev_last`.
    #[cfg(feature = "integrated-browser")]
    typed_clean: HashMap<BrowserId, (usize, usize)>,
    /// Whose browser sessions the window knows for certain, from this run's
    /// model or a record an earlier run saved.
    #[cfg(feature = "integrated-browser")]
    known: owners::Known,
    /// The record [`Self::known`] came from may leave an agent's session
    /// out: see [`Recorded::partial`].
    #[cfg(feature = "integrated-browser")]
    record_partial: bool,
    /// Saves [`Self::known`] beside the window's workspace; `None` when the
    /// workspace isn't saved.
    #[cfg(feature = "integrated-browser")]
    owners_file: Option<Arc<owners::Writer>>,
    /// The address a browser pane's address bar offers when it next starts,
    /// in place of the page it opens blank instead of: a copy of a page that
    /// may be an agent's, or a waiting pane the person opened blank.
    #[cfg(feature = "integrated-browser")]
    unloaded: HashMap<CardId, Url>,
    /// Waiting panes the person opened blank rather than wait, by the
    /// session they run in this window. Their saved session stays the page
    /// whose owner is unknown, so a later start waits for it again, and an
    /// agent's page reopens in the agent's profile where it was. Until the
    /// window learns whose the page is, what the person does in the pane is
    /// this run's only.
    #[cfg(feature = "integrated-browser")]
    standing_in: HashMap<CardId, crate::model::BrowserSession>,
}

/// A line under a browser pane's toolbar.
#[cfg(feature = "integrated-browser")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    text: String,
    /// Its number, as [`State::last_notice`] gave it.
    number: u64,
    /// It says the person took the page over, which the warning about the
    /// agent's code then begins with.
    took_over: bool,
}

impl State {
    /// The window installed a complete model, or observed an edge, at
    /// `sequence`.
    pub(super) fn known_through(&mut self, sequence: u64) {
        self.through = Some(self.through.map_or(sequence, |held| held.max(sequence)));
    }

    /// The window joined another registry, whose edges are not this one's.
    pub(super) fn forget_registry(&mut self) {
        self.through = None;
    }

    /// The window connected to the daemon again: a take-over it refused
    /// before may be granted now.
    pub(super) fn reconnected(&mut self) {
        #[cfg(feature = "integrated-browser")]
        self.refused.clear();
    }

    /// The state of a window whose workspace is saved at `database`, with
    /// the owners an earlier run recorded beside it.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn beside(database: Option<&std::path::Path>) -> Self {
        let owners_file =
            database.map(|database| owners::Writer::new(owners::path_beside(database)));
        let (known, whole) = owners_file.as_ref().map_or_else(
            || (owners::Known::default(), true),
            |file| owners::load(file.path()),
        );
        Self {
            known,
            record_partial: !whole,
            owners_file,
            ..Self::default()
        }
    }

    /// The window knew `browser` to be the person's on an earlier run.
    #[cfg(all(test, feature = "integrated-browser"))]
    pub(super) fn recorded_persons(&mut self, browser: BrowserId) {
        self.known.persons.insert(browser);
    }

    /// The window knew `browser` to be `lineage`'s on an earlier run.
    #[cfg(all(test, feature = "integrated-browser"))]
    pub(super) fn recorded_agents(&mut self, browser: BrowserId, lineage: Lineage) {
        self.known.agents.insert(browser, lineage);
    }

    /// Whether the window has `browser` recorded as the person's.
    #[cfg(all(test, feature = "integrated-browser"))]
    pub(super) fn records_persons(&self, browser: BrowserId) -> bool {
        self.known.persons.contains(&browser)
    }

    /// Makes waiting pane `card` have waited `by` longer.
    #[cfg(all(test, feature = "integrated-browser"))]
    pub(super) fn backdate_wait(&mut self, card: CardId, by: Duration) {
        if let Some(since) = self.waiting.get_mut(&card) {
            *since -= by;
        }
    }

    #[cfg(not(feature = "integrated-browser"))]
    pub(super) fn beside(_database: Option<&std::path::Path>) -> Self {
        Self::default()
    }
}

/// How long a browser pane waits to learn whose it is before it says it is
/// waiting for the daemon. Long enough that a daemon starting with the
/// window answers first.
#[cfg(feature = "integrated-browser")]
pub(super) const OWNERS_OVERDUE: Duration = Duration::from_secs(5);

/// Points `session` at the blank page, with no history, and answers the
/// address it had.
#[cfg(feature = "integrated-browser")]
fn blank_session(session: &mut crate::model::BrowserSession) -> Url {
    let blank = Url::parse(crate::browser_agent::BLANK_PAGE).expect("the blank page is a URL");
    session.history = vec![blank.clone()];
    session.history_index = 0;
    session.scroll_x = 0.0;
    session.scroll_y = 0.0;
    std::mem::replace(&mut session.current_url, blank)
}

/// Whose profile a browser pane runs in.
#[cfg(any(test, feature = "integrated-browser"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
    Person,
    Agent(Lineage),
    /// The window can't tell yet.
    Unknown,
}

/// The browser sessions the window has known for certain to be the
/// person's and agents', which stay so.
#[cfg(any(test, feature = "integrated-browser"))]
#[derive(Clone, Copy)]
pub(super) struct Recorded<'a> {
    pub persons: &'a HashSet<BrowserId>,
    pub agents: &'a HashMap<BrowserId, Lineage>,
    /// The record they came from may leave an agent's session out: it is
    /// missing, damaged, or from before agents' sessions were kept.
    pub partial: bool,
}

/// Whose pane `card`, showing browser session `browser`, is, from the
/// window's model: see the module's documentation. `through` is
/// [`State::through`]; `view_sequences` is how new each view the window
/// holds is. A window with no model, as when the daemon is away or has none
/// to give, knows only what is `recorded`.
///
/// Also answers whether the window knows it for certain, so a later start
/// may rely on it without the daemon: from the daemon's list, the record,
/// or a view whose edges the window has all seen. A pane in no view shows
/// only that no view the daemon serves holds it now; that it never held an
/// agent's page is the record's to say.
#[cfg(any(test, feature = "integrated-browser"))]
pub(super) fn owner(
    model: &WorkspaceModel,
    through: Option<u64>,
    view_sequences: &HashMap<Scope, u64>,
    recorded: Recorded<'_>,
    card: CardId,
    browser: BrowserId,
) -> (Owner, bool) {
    if let Some(agent) = model
        .browser_agents
        .iter()
        .find(|agent| agent.browser == browser)
    {
        return (Owner::Agent(agent.lineage), true);
    }
    if let Some(lineage) = recorded.agents.get(&browser) {
        return (Owner::Agent(*lineage), true);
    }
    if recorded.persons.contains(&browser) {
        return (Owner::Person, true);
    }
    let Some(through) = through else {
        return (Owner::Unknown, false);
    };
    let shown_in = model
        .views
        .iter()
        .find(|view| view.panes.iter().any(|pane| pane.id == card));
    match shown_in {
        // Only this window holds it, so the daemon can't have opened it
        // since; a whole record names it if it was an agent's before.
        None if recorded.partial => (Owner::Unknown, false),
        None => (Owner::Person, false),
        Some(view)
            if view_sequences
                .get(&view.scope)
                .is_some_and(|seen| *seen > through) =>
        {
            (Owner::Unknown, false)
        }
        Some(_) => (Owner::Person, true),
    }
}

/// The agent profile a lineage's pages run in.
#[cfg(feature = "integrated-browser")]
pub(super) fn profile(lineage: Lineage) -> Option<crate::browser::Profile> {
    crate::browser::Profile::new(lineage.0.as_uuid().simple().to_string())
}

/// How a browser pane may start.
#[cfg(feature = "integrated-browser")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Launch {
    /// In the person's profile, or the agent's it names.
    Open(Option<crate::browser::Profile>),
    /// Not until the window knows whose it is.
    Wait,
    /// Never: it is an agent's, and this engine has no profile apart from
    /// the person's to open it in.
    Unsupported,
}

/// How a pane with `owner` may start, under an engine that does or doesn't
/// run each agent's pages in a profile of their own.
#[cfg(feature = "integrated-browser")]
pub(super) fn launch(owner: Owner, separates_profiles: bool) -> Launch {
    match owner {
        Owner::Person => Launch::Open(None),
        Owner::Unknown => Launch::Wait,
        Owner::Agent(lineage) => match profile(lineage) {
            Some(profile) if separates_profiles => Launch::Open(Some(profile)),
            _ => Launch::Unsupported,
        },
    }
}

/// What the indicator says for a pane under `control`, in a window that does
/// or doesn't run agents' pages: a chip with its agent's name, the sentence
/// its tooltip carries, and the hand-over its button offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Indicator {
    pub chip: String,
    pub tip: String,
    pub action: Option<HandOver>,
    /// The agent is connected to the page now, so the chip shows it live.
    pub live: bool,
}

/// The button beside the chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HandOver {
    pub label: &'static str,
    /// The accessible name, which says whose page it is.
    pub name: String,
    pub control: BrowserControl,
}

/// The longest agent name the chip shows whole.
const INDICATOR_NAME: usize = 16;

/// Whether, and if not why not, this window runs agents' pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentPages {
    Run,
    /// The engine has no profile apart from the person's to run one in.
    #[cfg_attr(
        not(feature = "integrated-browser"),
        allow(dead_code, reason = "a browserless window has no engine")
    )]
    EngineCannot,
    /// Browserless, nothing runs a page.
    #[cfg_attr(
        feature = "integrated-browser",
        allow(dead_code, reason = "this window has a browser")
    )]
    NoBrowser,
}

pub(super) fn indicator(
    name: &str,
    control: BrowserControl,
    pages: AgentPages,
    connected: bool,
) -> Indicator {
    let mut chip: String = name.chars().take(INDICATOR_NAME).collect();
    if name.chars().nth(INDICATOR_NAME).is_some() {
        chip.push('…');
    }
    match control {
        // Nothing runs the page here, so neither of them can use it and
        // there is nothing to hand over.
        BrowserControl::Agent | BrowserControl::Person if pages != AgentPages::Run => Indicator {
            chip,
            tip: format!(
                "{name} opened this page. {}",
                match pages {
                    AgentPages::NoBrowser => "Agents' pages need the integrated browser.",
                    _ => "This browser engine can't open agents' pages.",
                }
            ),
            action: None,
            live: false,
        },
        BrowserControl::Agent => Indicator {
            chip,
            // The agent connected may be one that controls the agents
            // which opened it, so it goes unnamed.
            tip: format!(
                "{name} opened this page and controls it.{} It runs signed out, apart from your sign-ins. Use the page or choose Take over to use it yourself.",
                if connected {
                    " An agent is connected to it now."
                } else {
                    ""
                }
            ),
            action: Some(HandOver {
                label: "Take over",
                name: if connected {
                    format!("Take over this page from {name}; an agent is connected to it now")
                } else {
                    format!("Take over this page from {name}")
                },
                control: BrowserControl::Person,
            }),
            live: connected,
        },
        BrowserControl::Person => Indicator {
            chip,
            tip: format!(
                "{name} opened this page, and you took it over. It still runs apart from your sign-ins, and {name} can use anything you sign into here once you return it."
            ),
            action: Some(HandOver {
                label: "Return",
                name: format!("Return this page to {name}"),
                control: BrowserControl::Agent,
            }),
            live: false,
        },
        BrowserControl::Ended => Indicator {
            chip,
            tip: format!("{name} opened this page. Its session has ended."),
            action: None,
            live: false,
        },
    }
}

/// The dot an agent's chip shows while an agent is connected to its page,
/// and the room for it while none is.
fn live_dot<'a>(tone: design::Tone, live: bool) -> Element<'a, Message> {
    const SIZE: f32 = 6.0;
    widget::container(widget::Space::new().width(SIZE).height(SIZE))
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                background: live.then(|| cosmic::iced::Background::Color(tone.resolve(theme))),
                border: cosmic::iced::Border {
                    radius: (SIZE / 2.0).into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

/// Whether this window runs agents' pages.
fn agent_pages() -> AgentPages {
    #[cfg(feature = "integrated-browser")]
    return if crate::browser::separates_profiles() {
        AgentPages::Run
    } else {
        AgentPages::EngineCannot
    };
    #[cfg(not(feature = "integrated-browser"))]
    AgentPages::NoBrowser
}

/// What a browser pane's notice says when the person asked an agent's page
/// to go to, or with `popup` open a window at, an address of `scheme`.
#[cfg(feature = "integrated-browser")]
fn refusal_notice(scheme: &str, popup: bool) -> String {
    let what = if popup { "a window" } else { "an address" };
    let address = if scheme.is_empty() {
        String::new()
    } else {
        format!(" ({scheme}:)")
    };
    if scheme.eq_ignore_ascii_case("file") {
        // Refused when a web page asks for one, or the file is on another
        // computer.
        return format!(
            "Blocked {what}{address}: an agent's page opens only files on this computer, and never from a web page"
        );
    }
    format!("Blocked {what}{address}: an agent's page opens only web pages and local files")
}

/// How long a notice stays under a browser pane's toolbar.
#[cfg(feature = "integrated-browser")]
const NOTICE: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub enum Action {
    /// Hand an agent's pane to the person or back: its button, or, with
    /// `pressed`, the person's first press or key in a page the agent
    /// controls.
    SetControl {
        browser: BrowserId,
        control: BrowserControl,
        pressed: bool,
    },
    ControlSet {
        browser: BrowserId,
        control: BrowserControl,
        pressed: bool,
        result: Result<(), String>,
    },
    /// A page in an agent's pane opened a popup, which the daemon was asked
    /// to open as another of the agent's panes.
    #[cfg(feature = "integrated-browser")]
    PopupOpened {
        opener: BrowserId,
        result: Result<(), String>,
    },
    /// A notice under a pane's toolbar has been read long enough.
    #[cfg(feature = "integrated-browser")]
    NoticeExpired { browser: BrowserId, number: u64 },
    /// A pane has waited [`OWNERS_OVERDUE`] to learn whose it is, so it says
    /// why.
    #[cfg(feature = "integrated-browser")]
    WaitOverdue,
    /// Open waiting pane `card` blank in the person's profile, with its
    /// address in the address bar.
    #[cfg(feature = "integrated-browser")]
    OpenBlank { card: CardId },
}

/// Sends one browser pane request as the person, off the UI thread.
fn request(
    browser_request: Request,
    answer: impl FnOnce(Result<(), String>) -> Action + Send + 'static,
) -> Task<Message> {
    use super::{request_failure::Activity, work_ui::transport};
    let context = transport::Context::capture();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let scoped = context.is_scoped();
            let mut client = context.connect_for(
                true,
                transport::Purpose::Mutation,
                Activity::ControlBrowser,
            )?;
            client
                .browser(browser_request)
                .map(|_| ())
                .map_err(|error| {
                    super::request_failure::message(error, Activity::ControlBrowser, scoped)
                })
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
        Message::BrowserAgent(answer(result))
    })
}

impl Cagents {
    /// The agent pane record for browser session `browser`, if an agent
    /// opened it.
    pub(super) fn browser_agent(&self, browser: BrowserId) -> Option<&BrowserAgent> {
        self.workspace_model
            .browser_agents
            .iter()
            .find(|agent| agent.browser == browser)
    }

    /// The agent pane record for card `card`, if it is an agent's browser
    /// pane.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn card_browser_agent(&self, card: CardId) -> Option<&BrowserAgent> {
        match &self.card_state(card)?.kind {
            CardKind::Browser(session) => self.browser_agent(session.id),
            _ => None,
        }
    }

    /// Whether agent pane `card`'s agent controls it now, rather than the
    /// person.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_driven(&self, card: CardId) -> bool {
        self.card_browser_agent(card)
            .is_some_and(|agent| agent.control == BrowserControl::Agent)
    }

    /// The open cards whose agents drive their pages.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn driven_browser_cards(&self) -> impl Iterator<Item = CardId> + '_ {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Browser(session) => Some((card.id, session.id)),
                _ => None,
            })
            .filter(|(_, browser)| {
                self.browser_agent(*browser)
                    .is_some_and(|agent| agent.control == BrowserControl::Agent)
            })
            .map(|(card, _)| card)
    }

    /// Tells each agent pane's engine whether its agent controls it now.
    /// Answers whether any changed.
    #[cfg(feature = "integrated-browser")]
    fn settle_driven_browsers(&mut self) -> bool {
        let driven: Vec<(CardId, bool)> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Browser(browser) if browser.profile.is_some() => {
                    let driven = self.browser_driven(*card);
                    (driven != browser.driven).then_some((*card, driven))
                }
                _ => None,
            })
            .collect();
        for (card, driven) in &driven {
            if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(card) {
                browser.driven = *driven;
                if let Err(error) = browser.handle.set_driven(*driven) {
                    tracing::debug!(?card, %error, "could not tell a browser pane who controls it");
                }
            }
        }
        !driven.is_empty()
    }

    /// The tab title of an agent's browser pane: its agent's name with what
    /// the pane is, as a delegated agent's tab carries its name.
    pub(super) fn browser_agent_title(&self, browser: BrowserId) -> Option<&str> {
        self.browser_agents.labels.get(&browser).map(String::as_str)
    }

    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_pane_owner(&self, card: CardId, browser: BrowserId) -> Owner {
        self.browser_pane_verdict(card, browser).0
    }

    /// [`owner`] for browser pane `card`, showing session `browser`, and
    /// whether the window knows it for certain.
    #[cfg(feature = "integrated-browser")]
    fn browser_pane_verdict(&self, card: CardId, browser: BrowserId) -> (Owner, bool) {
        owner(
            &self.workspace_model,
            self.browser_agents.through,
            &self.shared_views.view_sequences,
            Recorded {
                persons: &self.browser_agents.known.persons,
                agents: &self.browser_agents.known.agents,
                partial: self.browser_agents.record_partial,
            },
            card,
            browser,
        )
    }

    /// Records browser session `browser` as the person's, for a later start
    /// without the daemon.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn remember_persons_browser(&mut self, browser: BrowserId) {
        if !self.is_agents_browser(browser) && self.browser_agents.known.persons.insert(browser) {
            self.save_owners(Some(browser));
        }
    }

    /// Records the agents' sessions in `agents`, and drops any from the
    /// person's that are among them, so no later start opens one in the
    /// person's profile.
    #[cfg(feature = "integrated-browser")]
    fn remember_agents_browsers(&mut self, agents: &[BrowserAgent]) {
        let known = &mut self.browser_agents.known;
        let mut changed = false;
        for agent in agents {
            changed |= known.agents.insert(agent.browser, agent.lineage) != Some(agent.lineage);
            changed |= known.persons.remove(&agent.browser);
        }
        if changed {
            self.save_owners(None);
        }
    }

    /// Saves whose panes are whose, keeping only the sessions of the
    /// window's panes: the person's while open, so they open without the
    /// daemon, and agents' while the window holds them at all, so one
    /// reopened after it closed is known to be an agent's page. `fresh` is a
    /// session of the person's whose pane isn't among the saved cards yet.
    #[cfg(feature = "integrated-browser")]
    fn save_owners(&mut self, fresh: Option<BrowserId>) {
        let mut open = HashSet::new();
        let mut held = HashSet::new();
        for card in self.durable.cards.iter() {
            if let CardKind::Browser(session) = &card.kind {
                held.insert(session.id);
                if card.existence.is_open() {
                    open.insert(session.id);
                }
            }
        }
        let listed: HashSet<BrowserId> = self
            .workspace_model
            .browser_agents
            .iter()
            .map(|agent| agent.browser)
            .collect();
        let known = &mut self.browser_agents.known;
        known
            .persons
            .retain(|browser| open.contains(browser) || Some(*browser) == fresh);
        known
            .agents
            .retain(|browser, _| held.contains(browser) || listed.contains(browser));
        if let Some(file) = &self.browser_agents.owners_file {
            file.save(known.clone());
        }
    }

    /// Whether browser session `browser` is one an agent opened, as far as
    /// the window knows: listed, or recorded for good.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn is_agents_browser(&self, browser: BrowserId) -> bool {
        self.browser_agent(browser).is_some()
            || self.browser_agents.known.agents.contains_key(&browser)
    }

    /// Whether browser pane `card` is waiting for the daemon to say whose it
    /// is, and has waited long enough to say so.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_waits_for_daemon(&self, card: CardId) -> bool {
        self.browser_agents
            .waiting
            .get(&card)
            .is_some_and(|since| since.elapsed() >= OWNERS_OVERDUE)
    }

    /// The task that redraws the panes that started waiting since it last
    /// ran once they have waited long enough to say why; none if no pane
    /// did.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_wait_deadline(&mut self) -> Task<Message> {
        if !std::mem::take(&mut self.browser_agents.wait_started) {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(OWNERS_OVERDUE).await;
            Message::BrowserAgent(Action::WaitOverdue)
        })
    }

    /// How browser pane `card` may start now. A pane that must wait is
    /// remembered, and starts once the window knows whose it is; the caller
    /// runs [`Self::browser_wait_deadline`] for it.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_launch(&mut self, card: CardId) -> Launch {
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|card| &card.kind) else {
            return Launch::Open(None);
        };
        let browser = session.id;
        let owner = match self.browser_pane_verdict(card, browser) {
            // The person opened it blank rather than wait: whoever's the
            // page is, the pane runs the person's own session.
            (Owner::Unknown, _) if self.browser_agents.standing_in.contains_key(&card) => {
                Owner::Person
            }
            // Known for certain to be the person's, which a later start
            // without the daemon can't ask.
            (Owner::Person, true) => {
                self.remember_persons_browser(browser);
                Owner::Person
            }
            (owner, _) => owner,
        };
        let launch = launch(owner, crate::browser::separates_profiles());
        if launch == Launch::Wait
            && let std::collections::hash_map::Entry::Vacant(entry) =
                self.browser_agents.waiting.entry(card)
        {
            entry.insert(Instant::now());
            self.browser_agents.wait_started = true;
        }
        launch
    }

    /// What browser pane `card`, whose saved session is `saved`, starts
    /// with now in `profile`: the session it runs, and the address its
    /// address bar offers if it opens blank in place of a page. Only the
    /// person's profile runs a stand-in's session.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_start(
        &self,
        card: CardId,
        saved: &crate::model::BrowserSession,
        profile: Option<&crate::browser::Profile>,
    ) -> (crate::model::BrowserSession, Option<Url>) {
        if profile.is_some() {
            return (saved.clone(), None);
        }
        let session = self.browser_stand_in(card).unwrap_or(saved).clone();
        (session, self.browser_agents.unloaded.get(&card).cloned())
    }

    /// Browser pane `card` started: its address bar has offered its draft.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_started(&mut self, card: CardId) {
        self.browser_agents.unloaded.remove(&card);
    }

    /// The session browser pane `card` runs in place of its saved one while
    /// it stands in: see [`State::standing_in`].
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_stand_in(&self, card: CardId) -> Option<&crate::model::BrowserSession> {
        self.browser_agents.standing_in.get(&card)
    }

    /// Whether `event`, from browser pane `card`'s runtime in `profile`,
    /// comes from a runtime the pane no longer runs, in a profile other than
    /// its owner's now: one closed as an agent's page found running in the
    /// person's profile, whose last reports may still be on their way. What
    /// it reports of its page isn't the pane's to save.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_event_is_stale(
        &self,
        card: CardId,
        profile: Option<&crate::browser::Profile>,
        event: &crate::browser::BrowserEvent,
    ) -> bool {
        use crate::browser::BrowserEvent;
        if !matches!(
            event,
            BrowserEvent::UrlChanged(_)
                | BrowserEvent::HistoryChanged { .. }
                | BrowserEvent::ScrollChanged { .. }
                | BrowserEvent::TitleChanged(_)
        ) {
            return false;
        }
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|state| &state.kind)
        else {
            return true;
        };
        // A runtime stays its pane's while the window can't tell whose the
        // page is, as when a view runs ahead of its edges: only a verdict
        // that runs the pane elsewhere makes its reports another's. A stand-in
        // runs the person's profile, and an agent's page never does.
        match launch(
            self.browser_pane_owner(card, session.id),
            crate::browser::separates_profiles(),
        ) {
            Launch::Open(owners) => owners.as_ref() != profile,
            Launch::Wait => false,
            Launch::Unsupported => true,
        }
    }

    /// The session browser pane `card` runs in this window, which its page's
    /// reports update: its saved one, or the one it stands in with.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_session_mut(
        &mut self,
        card: CardId,
    ) -> Option<&mut crate::model::BrowserSession> {
        if self.browser_agents.standing_in.contains_key(&card) {
            return self.browser_agents.standing_in.get_mut(&card);
        }
        match &mut self.card_state_mut(card)?.kind {
            CardKind::Browser(session) => Some(session),
            _ => None,
        }
    }

    /// Makes new pane `card`, a copy of browser pane `source_card` showing
    /// session `source`, or that pane reopened, start blank unless the
    /// window knows `source` to be the person's, with its address in the
    /// address bar. The copy is the person's, and a page that may be an
    /// agent's never loads with the person's sign-ins on the window's say
    /// alone. Its session must be new.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn copy_browser_session(
        &mut self,
        card: CardId,
        source_card: CardId,
        source: BrowserId,
        session: &mut crate::model::BrowserSession,
    ) {
        let persons = !self.browser_agents.standing_in.contains_key(&source_card)
            && self.browser_pane_owner(source_card, source) == Owner::Person;
        if !persons {
            let address = blank_session(session);
            self.browser_agents.unloaded.insert(card, address);
        }
        self.remember_persons_browser(session.id);
    }

    /// Whether `card` is an agent's pane that this engine never loads.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_unsupported(&self, card: CardId) -> bool {
        !crate::browser::separates_profiles() && self.card_browser_agent(card).is_some()
    }

    /// Brings the window up to date with its model's agent panes after the
    /// model changed: their titles, panes that must reopen in an agent's
    /// profile, and panes that waited to learn whose they are.
    pub(super) fn settle_browser_agents(&mut self) -> (Task<Message>, Projection) {
        let mut tasks = Vec::new();
        let mut projection = Projection::Unchanged;
        // Before an agent's page is reopened, so it reopens at its own page.
        #[cfg(feature = "integrated-browser")]
        self.settle_stand_ins();
        if self.browser_agents.seen != self.workspace_model.browser_agents {
            let agents = self.workspace_model.browser_agents.clone();
            self.browser_agents.labels = agents
                .iter()
                .map(|agent| {
                    (
                        agent.browser,
                        crate::agent_execution::agent_label(&agent.name, Some(browser_host::TITLE)),
                    )
                })
                .collect();
            // A hand-over the model now shows, or can no longer show, is
            // no longer waited on.
            self.browser_agents.requested.retain(|browser, control| {
                agents.iter().any(|agent| {
                    agent.browser == *browser
                        && agent.control != *control
                        && agent.control != BrowserControl::Ended
                })
            });
            #[cfg(feature = "integrated-browser")]
            let seen = &self.browser_agents.seen;
            #[cfg(feature = "integrated-browser")]
            self.browser_agents.refused.retain(|browser| {
                let control = |list: &[BrowserAgent]| {
                    list.iter()
                        .find(|agent| agent.browser == *browser)
                        .map(|agent| agent.control)
                };
                control(&agents).is_some() && control(&agents) == control(seen)
            });
            #[cfg(feature = "integrated-browser")]
            self.remember_agents_browsers(&agents);
            #[cfg(feature = "integrated-browser")]
            self.settle_lingering(&agents);
            self.browser_agents.seen = agents;
            #[cfg(feature = "integrated-browser")]
            if self.reopen_agent_pages() | self.settle_driven_browsers() {
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
            tasks.push(self.sync_chrome());
            projection = Projection::Full;
        }
        #[cfg(feature = "integrated-browser")]
        if self.resume_waiting_browsers() {
            tasks.push(cosmic::task::message(Message::LifecycleSweep));
            projection = Projection::Full;
        }
        let task = if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        };
        (task, projection)
    }

    /// Ends the stand-in of each pane the person opened blank whose owner
    /// the window now knows. An agent's goes back to its saved page, in the
    /// agent's profile; the person's runs on, and saves what it shows.
    #[cfg(feature = "integrated-browser")]
    fn settle_stand_ins(&mut self) {
        let cards: Vec<CardId> = self.browser_agents.standing_in.keys().copied().collect();
        for card in cards {
            // A closed pane's stand-in goes with it: reopened, it is a copy.
            let owner = match self.card_state(card) {
                Some(state) if state.existence.is_open() => match &state.kind {
                    CardKind::Browser(session) => Some(self.browser_pane_owner(card, session.id)),
                    _ => None,
                },
                _ => None,
            };
            if owner == Some(Owner::Unknown) {
                continue;
            }
            let live = self.browser_agents.standing_in.remove(&card);
            self.browser_agents.unloaded.remove(&card);
            if owner == Some(Owner::Person)
                && let Some(live) = live
                && let Some(CardKind::Browser(session)) =
                    self.card_state_mut(card).map(|state| &mut state.kind)
            {
                *session = live;
                let browser = session.id;
                self.persist();
                // This window made the session it stood in with, which no
                // agent's page ever ran.
                self.remember_persons_browser(browser);
            }
        }
    }

    /// Closes each agent's page found running in the person's profile and
    /// opens it again in its agent's. Answers whether any was.
    #[cfg(feature = "integrated-browser")]
    fn reopen_agent_pages(&mut self) -> bool {
        let misplaced: Vec<CardId> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Browser(browser) if browser.profile.is_none() => {
                    let CardKind::Browser(session) = &self.card_state(*card)?.kind else {
                        return None;
                    };
                    self.browser_agent(session.id).map(|_| *card)
                }
                _ => None,
            })
            .collect();
        for card in &misplaced {
            tracing::warn!(
                ?card,
                "an agent's browser pane ran in the person's profile; reopening it in the agent's"
            );
            if let Some(CardRuntime::Browser(browser)) = self.cards.remove(card) {
                let _ = browser.handle.set_visible(false);
                self.begin_browser_teardown(browser.handle);
            }
            self.cards.insert(*card, CardRuntime::Loading);
            self.lifecycle.register(
                *card,
                self.exposure(*card),
                Residency::Hibernated,
                Instant::now(),
            );
            self.set_residency(*card, Residency::Hibernated);
        }
        !misplaced.is_empty()
    }

    /// Returns each waiting pane whose owner the window now knows to the
    /// lifecycle, which starts it. Answers whether any was.
    #[cfg(feature = "integrated-browser")]
    fn resume_waiting_browsers(&mut self) -> bool {
        if self.browser_agents.waiting.is_empty() {
            return false;
        }
        let waiting = std::mem::take(&mut self.browser_agents.waiting);
        let mut resumed = false;
        for (card, since) in waiting {
            let Some(browser) = self.card_state(card).and_then(|state| match &state.kind {
                CardKind::Browser(session) if state.existence.is_open() => Some(session.id),
                _ => None,
            }) else {
                continue;
            };
            if !matches!(self.cards.get(&card), Some(CardRuntime::Loading)) {
                continue;
            }
            if self.browser_pane_owner(card, browser) == Owner::Unknown {
                self.browser_agents.waiting.insert(card, since);
                continue;
            }
            self.lifecycle.register(
                card,
                self.exposure(card),
                Residency::Hibernated,
                Instant::now(),
            );
            self.set_residency(card, Residency::Hibernated);
            resumed = true;
        }
        resumed
    }

    /// The message the person's first press or key in agent pane `card`
    /// sends, while the agent controls it: it takes the page over, and the
    /// input still reaches the page.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_take_over_on_input(&self, card: CardId) -> Option<Message> {
        let agent = self.card_browser_agent(card)?;
        (agent.control == BrowserControl::Agent
            && !self.workspace_write_held()
            && !self.browser_agents.requested.contains_key(&agent.browser)
            && !self.browser_agents.refused.contains(&agent.browser))
        .then_some(Message::BrowserAgent(Action::SetControl {
            browser: agent.browser,
            control: BrowserControl::Person,
            pressed: true,
        }))
    }

    /// Input in an agent-controlled page needs the same hand-over as its button.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_input_waits_for_workspace(&self, card: CardId) -> bool {
        self.workspace_write_held() && self.browser_driven(card)
    }

    /// Runs `task`, a toolbar action on agent pane `card` (going back or
    /// forward, reloading, stopping or opening an address), taking the page
    /// over first while the agent controls it, as a press in the page would.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_toolbar_action(
        &self,
        card: CardId,
        task: Task<Message>,
    ) -> Task<Message> {
        match self.browser_take_over_on_input(card) {
            Some(take_over) => cosmic::task::message(take_over).chain(task),
            None => task,
        }
    }

    /// Asks the daemon to open a popup from agent pane `opener` as another
    /// of its agent's panes; one it refuses is blocked, never opened in the
    /// person's profile. A page that runs in an agent's profile whose agent
    /// has ended, or that the model no longer lists, can't open one at all.
    /// `None` when `opener` is the person's page, whose popups open as the
    /// person's.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_popup(
        &mut self,
        opener: CardId,
        url: Url,
    ) -> Option<Task<Message>> {
        let in_agent_profile = matches!(
            self.cards.get(&opener),
            Some(CardRuntime::Browser(browser)) if browser.profile.is_some()
        );
        let agent = self.card_browser_agent(opener).cloned();
        let listed = agent.is_some();
        let Some(agent) = agent.filter(|agent| agent.control != BrowserControl::Ended) else {
            if !in_agent_profile && !listed {
                return None;
            }
            let Some(CardKind::Browser(session)) = self.card_state(opener).map(|card| &card.kind)
            else {
                return Some(Task::none());
            };
            let browser = session.id;
            tracing::info!(%browser, "blocked a popup from a page in an agent's profile that no agent has");
            let notice = if listed {
                "Blocked a popup: the agent that opened this page has ended"
            } else {
                "Blocked a popup from this page"
            };
            return Some(self.show_notice(browser, notice.into()));
        };
        if self.refuse_workspace_write() {
            // Keep the popup in its agent's ownership. A held request must
            // never fall through to opening it in the person's profile.
            return Some(Task::none());
        }
        let opener = agent.browser;
        Some(request(
            Request::Popup {
                opener,
                url,
                operation: uuid::Uuid::new_v4(),
            },
            move |result| Action::PopupOpened { opener, result },
        ))
    }

    pub(super) fn update_browser_agent(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::SetControl {
                browser,
                control,
                pressed,
            } => {
                let Some(agent) = self.browser_agent(browser) else {
                    return Task::none();
                };
                if agent.control == control
                    || agent.control == BrowserControl::Ended
                    || self.browser_agents.requested.get(&browser) == Some(&control)
                {
                    return Task::none();
                }
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                self.browser_agents.requested.insert(browser, control);
                request(Request::SetControl { browser, control }, move |result| {
                    Action::ControlSet {
                        browser,
                        control,
                        pressed,
                        result,
                    }
                })
            }
            Action::ControlSet {
                browser,
                control,
                pressed,
                result,
            } => {
                // Granted: the model already shows it, or its edge will.
                if result.is_ok()
                    && self.browser_agent(browser).is_none_or(|agent| {
                        agent.control == control || agent.control == BrowserControl::Ended
                    })
                    && self.browser_agents.requested.get(&browser) == Some(&control)
                {
                    self.browser_agents.requested.remove(&browser);
                }
                // A press that only meant to focus the page took it over;
                // say so. Return sits beside the indicator in the toolbar.
                #[cfg(feature = "integrated-browser")]
                if result.is_ok()
                    && pressed
                    && control == BrowserControl::Person
                    && let Some(agent) = self.browser_agent(browser)
                {
                    let notice = format!("You took over from {}.", agent.name);
                    return self.show_notice_of(browser, notice, true);
                }
                #[cfg(not(feature = "integrated-browser"))]
                let _ = pressed;
                if let Err(message) = result {
                    if self.browser_agents.requested.get(&browser) == Some(&control) {
                        self.browser_agents.requested.remove(&browser);
                    }
                    #[cfg(feature = "integrated-browser")]
                    if control == BrowserControl::Person {
                        self.browser_agents.refused.insert(browser);
                    }
                    tracing::warn!(%browser, ?control, %message, "an agent browser pane's hand-over failed");
                    self.status = Some(
                        TransientNotice::error(match control {
                            BrowserControl::Person => "Couldn't take over this page",
                            _ => "Couldn't return this page",
                        })
                        .with_details(message)
                        .answering_request(),
                    );
                }
                Task::none()
            }
            #[cfg(feature = "integrated-browser")]
            Action::PopupOpened { opener, result } => {
                let Err(message) = result else {
                    return Task::none();
                };
                // The popup would run in the person's profile, under the
                // person's logins, on a page's say alone; it is blocked.
                tracing::info!(%opener, %message, "blocked an agent page's popup the daemon refused");
                let notice = self.blocked_popup_notice(opener, &message);
                self.show_notice(opener, notice)
            }
            #[cfg(feature = "integrated-browser")]
            Action::WaitOverdue => Task::none(),
            #[cfg(feature = "integrated-browser")]
            Action::OpenBlank { card } => self.open_waiting_browser_blank(card),
            #[cfg(feature = "integrated-browser")]
            Action::NoticeExpired { browser, number } => {
                if self
                    .browser_agents
                    .notices
                    .get(&browser)
                    .is_some_and(|notice| notice.number == number)
                {
                    self.browser_agents.notices.remove(&browser);
                }
                Task::none()
            }
        }
    }

    /// Shows `text` under browser pane `browser`'s toolbar for a while, in
    /// place of any notice it showed. The same notice again only shows
    /// longer, so a page that repeats what was refused adds nothing.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn show_notice(&mut self, browser: BrowserId, text: String) -> Task<Message> {
        self.show_notice_of(browser, text, false)
    }

    /// [`Self::show_notice`], saying the person took the page over when
    /// `took_over`.
    #[cfg(feature = "integrated-browser")]
    fn show_notice_of(
        &mut self,
        browser: BrowserId,
        text: String,
        took_over: bool,
    ) -> Task<Message> {
        self.browser_agents.last_notice += 1;
        let number = self.browser_agents.last_notice;
        self.browser_agents.notices.insert(
            browser,
            Notice {
                text,
                number,
                took_over,
            },
        );
        cosmic::task::future(async move {
            tokio::time::sleep(NOTICE).await;
            Message::BrowserAgent(Action::NoticeExpired { browser, number })
        })
    }

    /// Why a popup from agent pane `opener` was blocked, as the person
    /// reads it, from the daemon's refusal `message`.
    #[cfg(feature = "integrated-browser")]
    fn blocked_popup_notice(&self, opener: BrowserId, message: &str) -> String {
        use crate::browser_agent::{MAX_BROWSERS_PER_LINEAGE, refusals};
        let agent = self.browser_agent(opener);
        if agent.is_none_or(|agent| agent.control == BrowserControl::Ended)
            || message.starts_with(refusals::SESSION_CLOSED)
        {
            return "Blocked a popup: the agent that opened this page has ended".into();
        }
        if refusals::kind(message) != Some("limit_reached") {
            return "Blocked a popup from this page".into();
        }
        // Which limit it was: the lineage's, or every agent's together.
        let lineage = agent.map(|agent| agent.lineage);
        let own = self
            .workspace_model
            .browser_agents
            .iter()
            .filter(|agent| {
                agent.control != BrowserControl::Ended && Some(agent.lineage) == lineage
            })
            .count();
        match agent {
            Some(agent) if own >= MAX_BROWSERS_PER_LINEAGE => format!(
                "Blocked a popup: {} already has {MAX_BROWSERS_PER_LINEAGE} pages open. Close one to open more.",
                agent.name
            ),
            _ => format!(
                "Blocked a popup: agents already have {} pages open. Close one to open more.",
                crate::browser_agent::MAX_AGENT_BROWSERS
            ),
        }
    }

    /// The person asked agent pane `card` to go to, or with `popup` open a
    /// window at, an address of `scheme` it may not: say why nothing opened.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_navigation_refused(
        &mut self,
        card: CardId,
        scheme: &str,
        popup: bool,
    ) -> Task<Message> {
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|card| &card.kind) else {
            return Task::none();
        };
        let browser = session.id;
        self.show_notice(browser, refusal_notice(scheme, popup))
    }

    /// Opens waiting browser pane `card` blank in the person's profile, its
    /// address in the address bar, for a person who won't wait for the
    /// daemon. Whose the page is is still unknown, so its saved session is
    /// left as it is and the pane isn't recorded as the person's: see
    /// [`State::standing_in`].
    #[cfg(feature = "integrated-browser")]
    fn open_waiting_browser_blank(&mut self, card: CardId) -> Task<Message> {
        if !self.browser_agents.waiting.contains_key(&card)
            || !matches!(self.cards.get(&card), Some(CardRuntime::Loading))
        {
            return Task::none();
        }
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|state| &state.kind)
        else {
            return Task::none();
        };
        let mut blank = session.clone();
        let address = blank_session(&mut blank);
        self.browser_agents.standing_in.insert(card, blank);
        self.browser_agents.unloaded.insert(card, address);
        self.browser_agents.waiting.remove(&card);
        self.lifecycle.register(
            card,
            self.exposure(card),
            Residency::Hibernated,
            Instant::now(),
        );
        self.set_residency(card, Residency::Hibernated);
        cosmic::task::message(Message::LifecycleSweep)
    }

    /// Marks each agent page that has left its agent's control since the
    /// window last looked, given `agents`, the model's list now: the agent's
    /// code may run on in it. A page back in its agent's control, or gone,
    /// is no longer marked. A page that had already left when the window
    /// first saw it was loaded anew in this run, and isn't marked, unless
    /// it opened as a popup beside one that is.
    #[cfg(feature = "integrated-browser")]
    fn settle_lingering(&mut self, agents: &[BrowserAgent]) {
        let state = &mut self.browser_agents;
        let seen = &state.seen;
        for agent in agents {
            let was_driven = seen.iter().any(|before| {
                before.browser == agent.browser && before.control == BrowserControl::Agent
            });
            match agent.control {
                BrowserControl::Agent => {
                    state.lingering.remove(&agent.browser);
                    state.clean.remove(&agent.browser);
                    state.typed_clean.remove(&agent.browser);
                }
                BrowserControl::Person | BrowserControl::Ended if was_driven => {
                    state.lingering.entry(agent.browser).or_insert(None);
                    state.clean.remove(&agent.browser);
                    state.typed_clean.remove(&agent.browser);
                }
                BrowserControl::Person | BrowserControl::Ended => {}
            }
        }
        let open: HashSet<BrowserId> = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Browser(session) => Some(session.id),
                _ => None,
            })
            .collect();
        let kept = |browser: &BrowserId| {
            open.contains(browser) && agents.iter().any(|agent| agent.browser == *browser)
        };
        state.lingering.retain(|browser, _| kept(browser));
        state.clean.retain(|browser, _| kept(browser));
        state.typed_clean.retain(|browser, _| kept(browser));
        // A page opens as the person's only as a popup of a page the person
        // has. One that opens beside a page that warns may be the warning
        // page's, whose code can reach into it, so it warns too.
        let warning: HashSet<Lineage> = agents
            .iter()
            .filter(|agent| state.lingering.contains_key(&agent.browser))
            .map(|agent| agent.lineage)
            .collect();
        for agent in agents {
            let new = !seen.iter().any(|before| before.browser == agent.browser);
            if new && agent.control != BrowserControl::Agent && warning.contains(&agent.lineage) {
                state.lingering.entry(agent.browser).or_insert(None);
            }
        }
    }

    /// Browser pane `card`'s history is `entries` now, at entry `current`:
    /// outside what the person loaded since its warning ended, it warns
    /// again.
    ///
    /// A frame's navigation adds an entry without the main frame starting a
    /// document, so only the history tells it from a step forward. A new
    /// entry drops those after the one it came from and ends the list:
    /// with none after it, the list grows by one; with two or more, it
    /// shrinks, which a step never does. With exactly one, a step forward
    /// whose page then rewrote its address with `replaceState` would read
    /// the same, so that page warns again, as stepping onto it should.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_history_moved(&mut self, card: CardId, entries: &[Url], current: usize) {
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|card| &card.kind) else {
            return;
        };
        let browser = session.id;
        let (before, from) = (session.history.as_slice(), session.history_index);
        let cancel_lingering = matches!(
            self.browser_agents.lingering.get(&browser).copied(),
            Some(Some(PendingLoad {
                arrival: DocumentArrival::Typed,
                entry,
            })) if from == entry && current < entry
        );
        let clean = self.browser_agents.clean.get(&browser).copied();
        let added = clean.is_some_and(|(first, last)| {
            let ahead = before.len().saturating_sub(from + 1);
            current == from + 1
                && ahead != 1
                && current + 1 == entries.len()
                && (first..=last).contains(&from)
                && before.get(..current) == Some(&entries[..current])
                && entries != before
        });
        if cancel_lingering {
            self.browser_agents.lingering.insert(browser, None);
        }
        let Some((first, last)) = clean else {
            return;
        };
        if added {
            self.browser_agents.clean.insert(browser, (first, current));
            self.browser_agents.typed_clean.remove(&browser);
        } else if !(first..=last).contains(&current) {
            self.browser_agents.clean.remove(&browser);
            self.browser_agents.typed_clean.remove(&browser);
            self.browser_agents.lingering.insert(browser, None);
        } else if let Some((entry, prev_last)) =
            self.browser_agents.typed_clean.get(&browser).copied()
            && from == entry
            && current < entry
        {
            self.browser_agents.typed_clean.remove(&browser);
            self.browser_agents
                .clean
                .insert(browser, (first, prev_last));
        }
    }

    /// Whether page `browser` carries the warning about its agent's code:
    /// while the window asks to take it over, so the row is in place before
    /// the page moves under the person's pointer, and once it left the
    /// agent's control until a load the person asked for.
    #[cfg(feature = "integrated-browser")]
    fn warns_of_agent_code(&self, browser: BrowserId) -> bool {
        self.browser_agents.lingering.contains_key(&browser)
            || (self.browser_agents.requested.get(&browser) == Some(&BrowserControl::Person)
                && self
                    .browser_agent(browser)
                    .is_some_and(|agent| agent.control == BrowserControl::Agent))
    }

    /// The rows under browser pane `browser`'s toolbar, in card `card`: the
    /// latest notice, and the warning about its agent's code, which takes
    /// in the notice that the person took the page over.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_notices<'a>(
        &'a self,
        card: CardId,
        browser: BrowserId,
    ) -> Vec<Element<'a, Message>> {
        let notice = self.browser_agents.notices.get(&browser);
        let warning = self.agent_code_warning(card, browser);
        let mut rows = Vec::new();
        if let Some(notice) = notice.filter(|notice| !(notice.took_over && warning.is_some())) {
            rows.push(
                widget::container(design::caption(notice.text.as_str()))
                    .padding([space::XXS, space::S])
                    .into(),
            );
        }
        if let Some(warning) = warning {
            let text = match notice.filter(|notice| notice.took_over) {
                Some(notice) => format!("{} {warning}", notice.text),
                None => warning,
            };
            let icon = widget::icon(Icon::Warning.handle())
                .size(design::ROW_ICON_SIZE)
                .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                    iced::widget::svg::Style {
                        color: Some(design::warning_color(theme)),
                    }
                })));
            rows.push(
                widget::container(
                    widget::row::with_children(vec![
                        icon.into(),
                        design::body(text).width(Length::Fill).into(),
                        crate::ui_controls::button::secondary("Reload page")
                            .id(card_control_id(card, "browser.reload-agent-code"))
                            .name("Reload this page")
                            .on_press(Message::BrowserReload(card))
                            .into(),
                    ])
                    .align_y(Alignment::Center)
                    .spacing(space::S),
                )
                .padding([space::XS, space::S])
                .into(),
            );
        }
        rows
    }

    /// What browser pane `card`, showing page `browser`, says about code
    /// its agent ran there, while it may still run: see
    /// [`Self::warns_of_agent_code`].
    #[cfg(feature = "integrated-browser")]
    pub(super) fn agent_code_warning(&self, card: CardId, browser: BrowserId) -> Option<String> {
        if !self.warns_of_agent_code(browser) || self.browser_agent_unsupported(card) {
            return None;
        }
        let agent = self.browser_agent(browser)?;
        let name = &agent.name;
        Some(match agent.control {
            BrowserControl::Ended => format!(
                "{name} has finished, but code it ran on this page may still be running and could see what you type. Reload before entering anything private."
            ),
            BrowserControl::Agent | BrowserControl::Person => format!(
                "Code {name} ran on this page may still be running and could see what you type. Reload before entering anything private."
            ),
        })
    }

    /// Loads in browser pane `card` what the person asked for with `load`,
    /// a reload or an address: freshly, forgetting what its agent may have
    /// left for it, on a page that warns of its agent's code. That warning
    /// ends when the new document arrives as `arrival`. A load the window
    /// couldn't ask for leaves it.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn person_load(
        &mut self,
        card: CardId,
        arrival: DocumentArrival,
        plain: impl FnOnce(&crate::browser::BrowserHandle) -> Result<(), crate::browser::BrowserError>,
        fresh: impl FnOnce(&crate::browser::BrowserHandle) -> Result<(), crate::browser::BrowserError>,
    ) -> Task<Message> {
        let session = match self.card_state(card).map(|card| &card.kind) {
            Some(CardKind::Browser(session)) => Some((session.id, session.history_index)),
            _ => None,
        };
        if let Some((browser, at)) = session
            && self.browser_agents.lingering.contains_key(&browser)
        {
            let Some(CardRuntime::Browser(runtime)) = self.cards.get(&card) else {
                return Task::none();
            };
            match fresh(&runtime.handle) {
                Ok(()) => {
                    // Replacing a typed load whose optimistic entry already
                    // advanced `history_index` still leaves from the same base.
                    let base = match self
                        .browser_agents
                        .lingering
                        .get(&browser)
                        .copied()
                        .flatten()
                    {
                        Some(PendingLoad {
                            arrival: DocumentArrival::Typed,
                            entry,
                        }) if at == entry => entry.saturating_sub(1),
                        _ => at,
                    };
                    let entry = match arrival {
                        DocumentArrival::Typed | DocumentArrival::Other => base + 1,
                        DocumentArrival::Reload | DocumentArrival::History => base,
                    };
                    self.browser_agents
                        .lingering
                        .insert(browser, Some(PendingLoad { arrival, entry }));
                }
                Err(error) => {
                    tracing::warn!(?card, %error, "browser command failed");
                    self.status = Some(TransientNotice::error(
                        "A browser operation failed".to_owned(),
                    ));
                }
            }
            return Task::none();
        }
        if arrival == DocumentArrival::Typed
            && let Some((browser, at)) = session
            && let Some(&(first, last)) = self.browser_agents.clean.get(&browser)
            && (first..=last).contains(&at)
        {
            let Some(CardRuntime::Browser(runtime)) = self.cards.get(&card) else {
                return Task::none();
            };
            match plain(&runtime.handle) {
                Ok(()) => {
                    let (entry, prev_last) =
                        match self.browser_agents.typed_clean.get(&browser).copied() {
                            Some((entry, prev_last)) if entry == at => (entry, prev_last),
                            _ => (at + 1, last),
                        };
                    self.browser_agents.clean.insert(browser, (first, entry));
                    self.browser_agents
                        .typed_clean
                        .insert(browser, (entry, prev_last));
                }
                Err(error) => {
                    tracing::warn!(?card, %error, "browser command failed");
                    self.status = Some(TransientNotice::error(
                        "A browser operation failed".to_owned(),
                    ));
                }
            }
            return Task::none();
        }
        super::browser_command(&self.cards, card, plain, &mut self.status)
    }

    /// Browser pane `card` began loading a document that came as `arrival`:
    /// the one the person asked for ends the warning about its agent's code.
    /// Its history then says whether it went back or forward out of what
    /// the person loaded: see [`Self::browser_history_moved`].
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_document_started(&mut self, card: CardId, arrival: DocumentArrival) {
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|card| &card.kind) else {
            return;
        };
        let (browser, at) = (session.id, session.history_index);
        let state = &mut self.browser_agents;
        if let Some(Some(pending)) = state.lingering.get(&browser).copied()
            && pending.arrival == arrival
        {
            state.lingering.remove(&browser);
            state.clean.insert(browser, (pending.entry, pending.entry));
            return;
        }
        // The entry the document takes: a reload keeps its own, and back
        // or forward lands where the history will say.
        let entry = match arrival {
            DocumentArrival::Reload => at,
            DocumentArrival::Typed | DocumentArrival::Other => at + 1,
            DocumentArrival::History => return,
        };
        if let Some((first, last)) = state.clean.get_mut(&browser) {
            if arrival == DocumentArrival::Typed
                && let Some((reserved, _)) = state.typed_clean.remove(&browser)
            {
                *last = reserved;
            } else if (*first..=*last).contains(&at) {
                // A new entry from a clean one drops those after it.
                *last = entry;
            }
        }
    }

    /// The indicator for an agent's browser pane, beside its address bar.
    pub(super) fn browser_agent_indicator<'a>(
        &'a self,
        card: CardId,
        browser: BrowserId,
    ) -> Option<Element<'a, Message>> {
        let agent = self.browser_agent(browser)?;
        let Indicator {
            chip,
            tip,
            action,
            live,
        } = indicator(
            &agent.name,
            agent.control,
            agent_pages(),
            self.browser_agent_connected(card),
        );
        let tone = match agent.control {
            BrowserControl::Agent => design::Tone::Themed(design::accent_color),
            BrowserControl::Person | BrowserControl::Ended => {
                design::Tone::Themed(design::muted_color)
            }
        };
        let mut parts = vec![
            widget::icon(Icon::Agent.handle()).size(12).into(),
            design::caption(chip)
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .class(cosmic::theme::Text::Default)
                .into(),
        ];
        // Room for the dot stays while the agent controls the page, so the
        // chip and the address bar beside it don't move as agents connect.
        if agent.control == BrowserControl::Agent && agent_pages() == AgentPages::Run {
            parts.push(live_dot(tone, live));
        }
        let chip = widget::container(
            widget::row::with_children(parts)
                .align_y(Alignment::Center)
                .spacing(space::XXS),
        )
        .padding([1.0, space::XS + space::XXS])
        .class(cosmic::theme::Container::custom(move |theme| {
            let color = tone.resolve(theme);
            let mut wash = color;
            wash.a *= 0.18;
            widget::container::Style {
                background: Some(cosmic::iced::Background::Color(wash)),
                text_color: Some(color),
                icon_color: Some(color),
                border: cosmic::iced::Border {
                    radius: design::RADIUS_XS.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }));
        let wait_reason = self
            .workspace_write_hold_reason()
            .filter(|_| action.is_some());
        let tip = match wait_reason {
            Some(reason) => format!("{tip} {reason}."),
            None => tip,
        };
        let mut row = vec![crate::interaction::tooltip_above(chip, tip)];
        if let Some(HandOver {
            label,
            name,
            control,
        }) = action
        {
            let pending = self.browser_agents.requested.contains_key(&browser);
            let hand_over = crate::ui_controls::button::quiet(label)
                .id(card_control_id(card, "browser.agent-control"))
                .name(name)
                .on_press_maybe((!pending && wait_reason.is_none()).then_some(
                    Message::BrowserAgent(Action::SetControl {
                        browser,
                        control,
                        pressed: false,
                    }),
                ));
            row.push(match wait_reason {
                Some(reason) => hand_over.disabled_reason(reason).into(),
                None => hand_over.into(),
            });
        }
        Some(
            widget::row::with_children(row)
                .align_y(Alignment::Center)
                .spacing(space::XXS)
                .into(),
        )
    }

    /// Whether an agent's DevTools connection is on card `card`'s page now.
    pub(super) fn browser_agent_connected(&self, card: CardId) -> bool {
        #[cfg(feature = "integrated-browser")]
        return matches!(
            self.cards.get(&card),
            Some(super::CardRuntime::Browser(browser)) if browser.agent_connected
        );
        #[cfg(not(feature = "integrated-browser"))]
        {
            let _ = card;
            false
        }
    }

    /// What a browser pane shows while it waits for the daemon to say whose
    /// it is.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_daemon_wait_placeholder<'a>(&self, card: CardId) -> Element<'a, Message> {
        widget::container(
            widget::container(
                widget::column::with_children(vec![
                    // Connected, the daemon is a moment from answering; its
                    // workspace store being away is its own notice's.
                    design::title(if self.daemon_health_ui.health.unavailable() {
                        "Waiting for the cagents daemon"
                    } else {
                        "Checking whose page this is"
                    })
                    .into(),
                    widget::text(
                        "This page opens once the daemon says whether you or an agent opened it, so an agent's page never opens with your sign-ins. Open blank opens the pane empty with its address filled in, so you can load it yourself.",
                    )
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                    crate::ui_controls::button::secondary("Open blank")
                        .id(card_control_id(card, "browser.open-blank"))
                        .name("Open this pane blank")
                        .on_press(Message::BrowserAgent(Action::OpenBlank { card }))
                        .into(),
                ])
                .spacing(space::S),
            )
            .class(cosmic::theme::Container::Secondary)
            .max_width(520)
            .padding(space::XL),
        )
        .center(Length::Fill)
        .into()
    }

    /// What an agent's pane shows instead of its page under an engine
    /// without profiles of its own.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_placeholder<'a>(&self) -> Element<'a, Message> {
        widget::container(
            widget::container(
                widget::column::with_children(vec![
                    design::title(crate::browser::AGENT_ENGINE_NEEDED).into(),
                    widget::text(
                        "Each agent's pages run apart from yours, with none of your sign-ins, which this engine can't do.",
                    )
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                ])
                .spacing(space::S),
            )
            .class(cosmic::theme::Container::Secondary)
            .max_width(520)
            .padding(space::XL),
        )
        .center(Length::Fill)
        .into()
    }
}

#[cfg(test)]
mod tests;
