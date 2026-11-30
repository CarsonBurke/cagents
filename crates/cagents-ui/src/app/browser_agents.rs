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
//! it knew to be the person's, from a model before it closed, open at once:
//! see [`owners`]. The rest wait, and once the daemon has been silent for
//! [`OWNERS_OVERDUE`] they say they are waiting for it.

use super::*;
#[cfg(feature = "integrated-browser")]
mod owners;
#[cfg(any(test, feature = "integrated-browser"))]
use crate::{
    agent_execution::Lineage,
    workspace_model::{WorkspaceModel, views::Scope},
};
use crate::{
    browser_agent::{BrowserAgent, BrowserControl, Request},
    model::BrowserId,
};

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
    /// Browser panes waiting to learn whose they are before they load.
    #[cfg(feature = "integrated-browser")]
    waiting: HashSet<CardId>,
    /// Hand-overs this window asked for that the model doesn't show yet.
    requested: HashMap<BrowserId, BrowserControl>,
    /// Agent panes whose take-over failed. Pressing in one again no longer
    /// asks, so a refusal that lasts doesn't repeat with every key; its
    /// button still does. Cleared when the pane's control changes.
    #[cfg(feature = "integrated-browser")]
    refused: HashSet<BrowserId>,
    /// The notice under an agent pane's toolbar after it was refused a
    /// popup, and the count that tells its expiry from a later notice's.
    #[cfg(feature = "integrated-browser")]
    blocked_popups: HashMap<BrowserId, (String, u64)>,
    #[cfg(feature = "integrated-browser")]
    notices: u64,
    /// Browser sessions the window has known to be the person's, from this
    /// run's model or a record an earlier run saved.
    #[cfg(feature = "integrated-browser")]
    persons: HashSet<BrowserId>,
    /// Saves [`Self::persons`] beside the window's workspace; `None` when
    /// the workspace isn't saved.
    #[cfg(feature = "integrated-browser")]
    owners_file: Option<Arc<owners::Writer>>,
    /// The daemon has been silent past [`OWNERS_OVERDUE`] since the window
    /// started.
    #[cfg(feature = "integrated-browser")]
    owners_overdue: bool,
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

    /// The state of a window whose workspace is saved at `database`, with
    /// the person's panes an earlier run recorded beside it.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn beside(database: Option<&std::path::Path>) -> Self {
        let owners_file =
            database.map(|database| owners::Writer::new(owners::path_beside(database)));
        Self {
            persons: owners_file
                .as_ref()
                .map(|file| owners::load(file.path()))
                .unwrap_or_default(),
            owners_file,
            ..Self::default()
        }
    }

    /// The window knew `browser` to be the person's on an earlier run.
    #[cfg(all(test, feature = "integrated-browser"))]
    pub(super) fn recorded_persons(&mut self, browser: BrowserId) {
        self.persons.insert(browser);
    }

    #[cfg(not(feature = "integrated-browser"))]
    pub(super) fn beside(_database: Option<&std::path::Path>) -> Self {
        Self::default()
    }
}

/// How long a window waits for the daemon before an agent's page, or one it
/// can't place, says it is waiting for the daemon. Long enough that a daemon
/// starting with the window answers first.
#[cfg(feature = "integrated-browser")]
pub(super) const OWNERS_OVERDUE: Duration = Duration::from_secs(5);

/// Whose profile a browser pane runs in.
#[cfg(any(test, feature = "integrated-browser"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owner {
    Person,
    Agent(Lineage),
    /// The window can't tell yet.
    Unknown,
}

/// Whose pane `card`, showing browser session `browser`, is, from the
/// window's model: see the module's documentation. `through` is
/// [`State::through`]; `view_sequences` is how new each view the window
/// holds is; `registry_unavailable` is a daemon that has no model to give,
/// whose panes are the person's; `persons` are the sessions the window has
/// known to be the person's, which stay so.
#[cfg(any(test, feature = "integrated-browser"))]
pub(super) fn owner(
    model: &WorkspaceModel,
    through: Option<u64>,
    view_sequences: &HashMap<Scope, u64>,
    registry_unavailable: bool,
    persons: &HashSet<BrowserId>,
    card: CardId,
    browser: BrowserId,
) -> Owner {
    if let Some(agent) = model
        .browser_agents
        .iter()
        .find(|agent| agent.browser == browser)
    {
        return Owner::Agent(agent.lineage);
    }
    if persons.contains(&browser) {
        return Owner::Person;
    }
    let Some(through) = through else {
        return if registry_unavailable {
            Owner::Person
        } else {
            Owner::Unknown
        };
    };
    let shown_in = model
        .views
        .iter()
        .find(|view| view.panes.iter().any(|pane| pane.id == card));
    match shown_in {
        // Only this window holds it, so the daemon can't have opened it.
        None => Owner::Person,
        Some(view)
            if view_sequences
                .get(&view.scope)
                .is_some_and(|seen| *seen > through) =>
        {
            Owner::Unknown
        }
        Some(_) => Owner::Person,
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

pub(super) fn indicator(name: &str, control: BrowserControl, runs: bool) -> Indicator {
    let mut chip: String = name.chars().take(INDICATOR_NAME).collect();
    if name.chars().nth(INDICATOR_NAME).is_some() {
        chip.push('…');
    }
    match control {
        // Nothing runs the page here, so neither of them can use it and
        // there is nothing to hand over.
        BrowserControl::Agent | BrowserControl::Person if !runs => Indicator {
            chip,
            tip: format!(
                "{name} opened this page. An agent's page opens only in the Chromium engine."
            ),
            action: None,
        },
        BrowserControl::Agent => Indicator {
            chip,
            tip: format!(
                "{name} opened this page and is using it. Press in the page or choose Take over to use it yourself."
            ),
            action: Some(HandOver {
                label: "Take over",
                name: format!("Take over this page from {name}"),
                control: BrowserControl::Person,
            }),
        },
        BrowserControl::Person => Indicator {
            chip,
            tip: format!(
                "{name} opened this page, and you have taken it over. {name} can't use it until you return it."
            ),
            action: Some(HandOver {
                label: "Return",
                name: format!("Return this page to {name}"),
                control: BrowserControl::Agent,
            }),
        },
        BrowserControl::Ended => Indicator {
            chip,
            tip: format!("{name} opened this page. Its session has ended."),
            action: None,
        },
    }
}

/// Whether this window runs agents' pages. Browserless, nothing runs a page;
/// Servo has no profile apart from the person's to run one in.
fn runs_agents_pages() -> bool {
    #[cfg(feature = "integrated-browser")]
    return crate::browser::separates_profiles();
    #[cfg(not(feature = "integrated-browser"))]
    false
}

/// How long the notice of a blocked popup stays under the toolbar.
#[cfg(feature = "integrated-browser")]
const BLOCKED_POPUP_NOTICE: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub enum Action {
    /// Hand an agent's pane to the person or back: its button, or the
    /// person's first press or key in a page the agent controls.
    SetControl {
        browser: BrowserId,
        control: BrowserControl,
    },
    ControlSet {
        browser: BrowserId,
        control: BrowserControl,
        result: Result<(), String>,
    },
    /// A page in an agent's pane opened a popup, which the daemon was asked
    /// to open as another of the agent's panes.
    #[cfg(feature = "integrated-browser")]
    PopupOpened {
        opener: BrowserId,
        result: Result<(), String>,
    },
    /// The notice of a blocked popup has been read long enough.
    #[cfg(feature = "integrated-browser")]
    PopupNoticeExpired { opener: BrowserId, notice: u64 },
    /// [`OWNERS_OVERDUE`] has passed since the window started.
    #[cfg(feature = "integrated-browser")]
    OwnersOverdue,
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

    /// The tab title of an agent's browser pane: its agent's name with what
    /// the pane is, as a delegated agent's tab carries its name.
    pub(super) fn browser_agent_title(&self, browser: BrowserId) -> Option<&str> {
        self.browser_agents.labels.get(&browser).map(String::as_str)
    }

    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_pane_owner(&self, card: CardId, browser: BrowserId) -> Owner {
        owner(
            &self.workspace_model,
            self.browser_agents.through,
            &self.shared_views.view_sequences,
            self.shared_views.registry_unavailable,
            &self.browser_agents.persons,
            card,
            browser,
        )
    }

    /// Records browser session `browser` as the person's, for a later start
    /// without the daemon. Only sessions of open browser panes are kept.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn remember_persons_browser(&mut self, browser: BrowserId) {
        if !self.browser_agents.persons.insert(browser) {
            return;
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
            .chain([browser])
            .collect();
        self.browser_agents
            .persons
            .retain(|browser| open.contains(browser));
        if let Some(file) = &self.browser_agents.owners_file {
            file.save(self.browser_agents.persons.iter().copied().collect());
        }
    }

    /// Drops from the record of the person's panes any the model lists as
    /// an agent's, so no later start opens one in the person's profile.
    #[cfg(feature = "integrated-browser")]
    fn forget_agents_browsers_as_persons(&mut self, agents: &[BrowserAgent]) {
        let before = self.browser_agents.persons.len();
        self.browser_agents
            .persons
            .retain(|browser| !agents.iter().any(|agent| agent.browser == *browser));
        if self.browser_agents.persons.len() != before
            && let Some(file) = &self.browser_agents.owners_file
        {
            file.save(self.browser_agents.persons.iter().copied().collect());
        }
    }

    /// Whether browser pane `card` is waiting for the daemon to say whose it
    /// is, and has waited long enough to say so.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_waits_for_daemon(&self, card: CardId) -> bool {
        self.browser_agents.owners_overdue
            && self.browser_agents.through.is_none()
            && self.browser_agents.waiting.contains(&card)
    }

    /// The task that marks the daemon overdue for the window's owners.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_owners_deadline() -> Task<Message> {
        cosmic::task::future(async {
            tokio::time::sleep(OWNERS_OVERDUE).await;
            Message::BrowserAgent(Action::OwnersOverdue)
        })
    }

    /// How browser pane `card` may start now. A pane that must wait is
    /// remembered, and starts once the window knows whose it is.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_launch(&mut self, card: CardId) -> Launch {
        let Some(CardKind::Browser(session)) = self.card_state(card).map(|card| &card.kind) else {
            return Launch::Open(None);
        };
        let browser = session.id;
        let launch = launch(
            self.browser_pane_owner(card, browser),
            crate::browser::separates_profiles(),
        );
        match launch {
            Launch::Wait => {
                self.browser_agents.waiting.insert(card);
            }
            // A daemon with no registry has no agents, so this is no guess.
            // A verdict from the model's views could be one, which
            // `reopen_agent_pages` corrects; recording it would repeat the
            // mistake at every later start.
            Launch::Open(None)
                if self.shared_views.registry_unavailable
                    && self.browser_agents.through.is_none() =>
            {
                self.remember_persons_browser(browser);
            }
            Launch::Open(_) | Launch::Unsupported => {}
        }
        launch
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
            self.forget_agents_browsers_as_persons(&agents);
            self.browser_agents.seen = agents;
            #[cfg(feature = "integrated-browser")]
            if self.reopen_agent_pages() {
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
        for card in waiting {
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
                self.browser_agents.waiting.insert(card);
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
            && !self.browser_agents.requested.contains_key(&agent.browser)
            && !self.browser_agents.refused.contains(&agent.browser))
        .then_some(Message::BrowserAgent(Action::SetControl {
            browser: agent.browser,
            control: BrowserControl::Person,
        }))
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
            return Some(self.show_blocked_popup(browser, "Blocked a popup from this page".into()));
        };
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
            Action::SetControl { browser, control } => {
                let Some(agent) = self.browser_agent(browser) else {
                    return Task::none();
                };
                if agent.control == control
                    || agent.control == BrowserControl::Ended
                    || self.browser_agents.requested.get(&browser) == Some(&control)
                {
                    return Task::none();
                }
                self.browser_agents.requested.insert(browser, control);
                request(Request::SetControl { browser, control }, move |result| {
                    Action::ControlSet {
                        browser,
                        control,
                        result,
                    }
                })
            }
            Action::ControlSet {
                browser,
                control,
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
                if let Err(message) = result {
                    if self.browser_agents.requested.get(&browser) == Some(&control) {
                        self.browser_agents.requested.remove(&browser);
                    }
                    #[cfg(feature = "integrated-browser")]
                    if control == BrowserControl::Person {
                        self.browser_agents.refused.insert(browser);
                    }
                    tracing::warn!(%browser, ?control, %message, "an agent browser pane's hand-over failed");
                    self.status = Some(TransientNotice::error(match control {
                        BrowserControl::Person => {
                            format!("Couldn't take over this page: {message}")
                        }
                        _ => format!("Couldn't return this page: {message}"),
                    }));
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
                let notice = self.blocked_popup_notice(opener);
                self.show_blocked_popup(opener, notice)
            }
            #[cfg(feature = "integrated-browser")]
            Action::OwnersOverdue => {
                self.browser_agents.owners_overdue = true;
                Task::none()
            }
            #[cfg(feature = "integrated-browser")]
            Action::PopupNoticeExpired { opener, notice } => {
                if self
                    .browser_agents
                    .blocked_popups
                    .get(&opener)
                    .is_some_and(|(_, shown)| *shown == notice)
                {
                    self.browser_agents.blocked_popups.remove(&opener);
                }
                Task::none()
            }
        }
    }

    /// Shows `notice` under browser pane `opener`'s toolbar for a while.
    #[cfg(feature = "integrated-browser")]
    fn show_blocked_popup(&mut self, opener: BrowserId, notice: String) -> Task<Message> {
        self.browser_agents.notices += 1;
        let id = self.browser_agents.notices;
        self.browser_agents
            .blocked_popups
            .insert(opener, (notice, id));
        cosmic::task::future(async move {
            tokio::time::sleep(BLOCKED_POPUP_NOTICE).await;
            Message::BrowserAgent(Action::PopupNoticeExpired { opener, notice: id })
        })
    }

    /// Why a popup from agent pane `opener` was blocked, as the person
    /// reads it.
    #[cfg(feature = "integrated-browser")]
    fn blocked_popup_notice(&self, opener: BrowserId) -> String {
        use crate::browser_agent::{MAX_AGENT_BROWSERS, MAX_BROWSERS_PER_LINEAGE};
        let open: Vec<&BrowserAgent> = self
            .workspace_model
            .browser_agents
            .iter()
            .filter(|agent| agent.control != BrowserControl::Ended)
            .collect();
        let lineage = self.browser_agent(opener).map(|agent| agent.lineage);
        let own = open
            .iter()
            .filter(|agent| Some(agent.lineage) == lineage)
            .count();
        if own >= MAX_BROWSERS_PER_LINEAGE {
            "Blocked a popup: this agent has as many pages open as it may".into()
        } else if open.len() >= MAX_AGENT_BROWSERS {
            "Blocked a popup: agents have as many pages open as they may".into()
        } else {
            "Blocked a popup from this page".into()
        }
    }

    /// The notice under agent pane `browser`'s toolbar, while one shows.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_notice<'a>(
        &'a self,
        browser: BrowserId,
    ) -> Option<Element<'a, Message>> {
        let (notice, _) = self.browser_agents.blocked_popups.get(&browser)?;
        Some(
            widget::container(design::caption(notice.as_str()))
                .padding([space::XXS, space::S])
                .into(),
        )
    }

    /// The indicator for an agent's browser pane, beside its address bar.
    pub(super) fn browser_agent_indicator<'a>(
        &'a self,
        card: CardId,
        browser: BrowserId,
    ) -> Option<Element<'a, Message>> {
        let agent = self.browser_agent(browser)?;
        let Indicator { chip, tip, action } =
            indicator(&agent.name, agent.control, runs_agents_pages());
        let tone = match agent.control {
            BrowserControl::Agent => design::Tone::Themed(design::accent_color),
            BrowserControl::Person | BrowserControl::Ended => {
                design::Tone::Themed(design::muted_color)
            }
        };
        let chip = widget::container(
            widget::row::with_children(vec![
                widget::icon(Icon::Agent.handle()).size(12).into(),
                design::caption(chip)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .class(cosmic::theme::Text::Default)
                    .into(),
            ])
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
        let mut row = vec![crate::interaction::tooltip_above(chip, tip)];
        if let Some(HandOver {
            label,
            name,
            control,
        }) = action
        {
            let pending = self.browser_agents.requested.contains_key(&browser);
            row.push(
                crate::ui_controls::button::quiet(label)
                    .id(card_control_id(card, "browser.agent-control"))
                    .name(name)
                    .on_press_maybe((!pending).then_some(Message::BrowserAgent(
                        Action::SetControl { browser, control },
                    )))
                    .into(),
            );
        }
        Some(
            widget::row::with_children(row)
                .align_y(Alignment::Center)
                .spacing(space::XXS)
                .into(),
        )
    }

    /// What a browser pane shows while it waits for the daemon to say whose
    /// it is.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_daemon_wait_placeholder<'a>(&self) -> Element<'a, Message> {
        widget::container(
            widget::container(
                widget::column::with_children(vec![
                    design::title("Waiting for the cagents daemon").into(),
                    widget::text(
                        "This page opens once the daemon says whether you or an agent opened it, so an agent's page never opens with your logins.",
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

    /// What an agent's pane shows instead of its page under an engine
    /// without profiles of its own.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn browser_agent_placeholder<'a>(&self) -> Element<'a, Message> {
        widget::container(
            widget::container(
                widget::column::with_children(vec![
                    design::title(crate::browser::AGENT_ENGINE_NEEDED).into(),
                    widget::text(
                        "Each agent's pages run apart from yours, which this browser engine can't do.",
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
