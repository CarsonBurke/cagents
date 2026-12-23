//! The Work pane's Agents view: a live multi-agent orchestration topology
//! (parent → child lineages, pending approvals, rate limits, and prompt-cache
//! warmth) alongside per-project, per-worktree, and per-channel context
//! rollups derived from the daemon's session directory.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Background, Border, Length, Padding},
    widget,
};

use crate::{
    agent::{ActivityState, Provider},
    agent_execution::{
        State as DelegationState,
        directory::{Member, Sessions},
        topology::{
            ChannelRollup, PendingApproval, ProjectRollup, RollupReport, ScopeRollup,
            SessionFilter, Topology, TopologyNode, WorktreeRollup, build_rollup_at, build_topology,
            member_needs_attention,
        },
    },
    chat::pricing::CostEstimate,
    design::{self, Tone, space},
    live_read::{LiveRead, Ticket},
    model::{ChannelId, TerminalId},
    sidebar::AttentionState,
    ui_controls::{
        Icon, badge, control_style, placeholder,
        search_toggle::{Event as SearchEvent, Ids as SearchIds, SearchToggle},
    },
    work_ui::Layout,
};

/// The search button the filter opens from, and returns to.
pub const FILTER_TOGGLE_ID: &str = "agents.filter.toggle";
/// The filter's field, while it is open.
pub const FILTER_ID: &str = "agents.filter";
/// The toggle that narrows the view to sessions needing attention.
pub const ATTENTION_CONTROL_ID: &str = "agents.attention";
/// How often the live session directory is read while the view is on
/// screen.
pub const POLL: std::time::Duration = std::time::Duration::from_secs(3);

const FILTER: SearchIds = SearchIds {
    button: FILTER_TOGGLE_ID,
    field: FILTER_ID,
};

/// Horizontal indentation per lineage depth level in the topology tree.
const DEPTH_INDENT: f32 = 22.0;

/// Live token and spend figures observed by the window for one chat session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_microusd: Option<u64>,
    pub cost_estimate: Option<CostEstimate>,
}

/// Rolled-up token and spend totals across a set of sessions (fleet, project,
/// worktree, or channel), keeping provider-reported billing separate from
/// API-equivalent estimates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CostRollup {
    pub reported_microusd: u64,
    pub reported_sessions: usize,
    pub estimated_microusd: u64,
    pub estimated_sessions: usize,
    pub estimated_partial: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl CostRollup {
    pub fn observe(&mut self, usage: &SessionUsage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        if let Some(reported) = usage.cost_microusd {
            self.reported_microusd = self.reported_microusd.saturating_add(reported);
            self.reported_sessions += 1;
        } else if let Some(estimate) = usage.cost_estimate {
            self.estimated_microusd = self.estimated_microusd.saturating_add(estimate.microusd);
            self.estimated_sessions += 1;
            self.estimated_partial |= estimate.partial;
        }
    }

    pub fn format_cost(&self) -> Option<String> {
        let reported = (self.reported_sessions > 0).then(|| format_dollars(self.reported_microusd));
        let estimated = (self.estimated_sessions > 0).then(|| {
            format!(
                "{} est.{}",
                format_dollars(self.estimated_microusd),
                if self.estimated_partial {
                    " · observed"
                } else {
                    ""
                }
            )
        });
        match (reported, estimated) {
            (Some(rep), Some(est)) => Some(format!("{rep} + {est}")),
            (Some(rep), None) => Some(rep),
            (None, Some(est)) => Some(est),
            (None, None) => None,
        }
    }

    pub fn format_io_tokens(&self) -> Option<String> {
        if self.input_tokens == 0 && self.output_tokens == 0 {
            return None;
        }
        Some(format!(
            "{} in / {} out",
            format_compact_count(self.input_tokens),
            format_compact_count(self.output_tokens)
        ))
    }
}

/// Formats micro-USD concisely (`<$0.01`, `$0.18`, `$12.40`).
pub fn format_dollars(microusd: u64) -> String {
    if microusd > 0 && microusd < 10_000 {
        "<$0.01".to_owned()
    } else {
        format!("${:.2}", microusd as f64 / 1_000_000.0)
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Open the Work pane on the Agents topology & rollups view.
    Open,
    /// A daemon session-directory read completed for the given request ticket.
    Loaded {
        ticket: Ticket,
        result: Result<Box<(Sessions, u64)>, String>,
    },
    /// Try again: reads the directory now, unless a read is in flight.
    Refresh,
    /// The schedule: reads the directory when a read is due.
    Due,
    /// Search toggle or query changed.
    Filter(SearchEvent),
    /// Toggle showing only sessions needing attention.
    ToggleAttention,
    /// Narrow to one provider, or `None` for all providers.
    Provider(Option<Provider>),
    /// Reset search query, attention toggle, and provider filter.
    ClearFilters,
    /// Focus the pane hosting this session.
    FocusSession(TerminalId),
    /// Switch the Work pane to another layout.
    Layout(Layout),
    /// Periodic wall-clock update so prompt-cache warmth stays fresh.
    Tick(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Open,
    Focus(widget::Id),
    Layout(Layout),
    Fetch(Ticket),
    FocusSession(TerminalId),
}

/// Cached topology, rollup, and cost projections derived from [`State`] inputs
/// so `view()` performs no directory clones or topology/rollup rebuilds on
/// redraws.
#[derive(Debug)]
struct DerivedView {
    has_any_sessions: bool,
    available_providers: Vec<Provider>,
    total_attention_count: usize,
    /// Filtered copy when filters are active; `None` borrows `State::directory`.
    filtered: Option<Sessions>,
    topology: Topology,
    rollup: RollupReport,
    costs: CostBreakdown,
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
    session_usage: HashMap<TerminalId, SessionUsage>,
    now_ms: u64,
    /// The directory's read: in flight, when it last succeeded, and why it
    /// last failed while the directory shown is what was read before.
    read: DirectoryRead,
    filter: SearchToggle,
    attention_only: bool,
    provider: Option<Provider>,
    hides_candidates: bool,
    derived: Option<DerivedView>,
    #[cfg(test)]
    topology_builds: u64,
}

impl State {
    pub fn offers_candidates(&self) -> bool {
        !self.hides_candidates
    }

    pub fn offer_candidates(&mut self, offered: bool) {
        self.hides_candidates = !offered;
    }

    pub fn fold_filter(&mut self) {
        let before = self.filter.query().to_owned();
        self.filter.fold();
        if self.filter.query() != before {
            self.rebuild_derived();
        }
    }

    /// Updates live token and spend figures observed for open chat panes.
    pub fn set_session_usage(&mut self, usage: HashMap<TerminalId, SessionUsage>) {
        if self.session_usage == usage {
            return;
        }
        self.session_usage = usage;
        if let (Some(directory), Some(derived)) = (&self.directory, &mut self.derived) {
            let active = derived.filtered.as_ref().unwrap_or(directory);
            derived.costs = CostBreakdown::from_sessions(active, &self.session_usage);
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
        self.derived = None;
        self.session_usage.clear();
        self.read.0.forget();
    }

    /// Installs a fixture directory directly (for tests and previews).
    #[cfg(test)]
    pub fn set_directory(&mut self, directory: Sessions, now_ms: u64) {
        self.directory = Some(directory);
        self.now_ms = now_ms;
        self.read.0.forget();
        self.rebuild_derived();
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
                    let (directory, now_ms) = *loaded;
                    self.directory = Some(directory);
                    self.now_ms = now_ms;
                    self.rebuild_derived();
                }
                None
            }
            Action::Refresh => self.read.0.retry().map(Effect::Fetch),
            Action::Due => self.freshen().map(Effect::Fetch),
            Action::Filter(event) => {
                let before = self.filter.query().to_owned();
                let focus = self.filter.update(event, FILTER).map(Effect::Focus);
                if self.filter.query() != before {
                    self.rebuild_derived();
                }
                focus
            }
            Action::ToggleAttention => {
                self.attention_only = !self.attention_only;
                self.rebuild_derived();
                None
            }
            Action::Provider(provider) => {
                self.provider = if self.provider == provider {
                    None
                } else {
                    provider
                };
                self.rebuild_derived();
                None
            }
            Action::ClearFilters => {
                self.attention_only = false;
                self.provider = None;
                let _ = self.filter.update(SearchEvent::Close, FILTER);
                self.rebuild_derived();
                None
            }
            Action::FocusSession(session) => Some(Effect::FocusSession(session)),
            Action::Layout(layout) => Some(Effect::Layout(layout)),
            Action::Tick(now_ms) => {
                if self.now_ms != now_ms {
                    self.now_ms = now_ms;
                    if let (Some(directory), Some(derived)) = (&self.directory, &mut self.derived) {
                        let active = derived.filtered.as_ref().unwrap_or(directory);
                        derived.rollup = build_rollup_at(active, self.now_ms);
                    }
                }
                None
            }
        }
    }

    fn has_active_filters(&self) -> bool {
        self.attention_only || self.provider.is_some() || !self.filter.query().trim().is_empty()
    }

    fn rebuild_derived(&mut self) {
        let Some(directory) = &self.directory else {
            self.derived = None;
            return;
        };
        let has_any_sessions = directory.caller.is_some() || !directory.sessions.is_empty();
        let mut providers = BTreeSet::new();
        let mut seen_attention = BTreeSet::new();
        let mut total_attention_count = 0usize;
        for member in directory.caller.iter().chain(&directory.sessions) {
            if let Some(provider) = member.session.provider {
                providers.insert(provider);
            }
            if seen_attention.insert(member.session.id) && member_needs_attention(member) {
                total_attention_count += 1;
            }
        }
        let filtered = if self.has_active_filters() {
            let filter = SessionFilter {
                provider: self.provider,
                attention: self.attention_only,
            };
            let query = crate::sidebar::fold_query(self.filter.query());
            let matches = |member: &Member| {
                filter.matches(member) && (query.is_empty() || member_matches_query(member, &query))
            };
            Some(Sessions {
                scope: directory.scope.clone(),
                caller: directory
                    .caller
                    .as_ref()
                    .filter(|member| matches(member))
                    .cloned(),
                sessions: directory
                    .sessions
                    .iter()
                    .filter(|member| matches(member))
                    .cloned()
                    .collect(),
            })
        } else {
            None
        };
        let active = filtered.as_ref().unwrap_or(directory);
        let topology = build_topology(active);
        #[cfg(test)]
        {
            self.topology_builds += 1;
        }
        let rollup = build_rollup_at(active, self.now_ms);
        let costs = CostBreakdown::from_sessions(active, &self.session_usage);
        self.derived = Some(DerivedView {
            has_any_sessions,
            available_providers: providers.into_iter().collect(),
            total_attention_count,
            filtered,
            topology,
            rollup,
            costs,
        });
    }

    fn available_providers(&self) -> &[Provider] {
        self.derived
            .as_ref()
            .map_or(&[], |derived| derived.available_providers.as_slice())
    }

    #[cfg(test)]
    fn filtered_directory(&self) -> Option<&Sessions> {
        let directory = self.directory.as_ref()?;
        Some(
            self.derived
                .as_ref()
                .and_then(|derived| derived.filtered.as_ref())
                .unwrap_or(directory),
        )
    }

    fn total_attention_count(&self) -> usize {
        self.derived
            .as_ref()
            .map_or(0, |derived| derived.total_attention_count)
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
            "Filter agents",
            !modal_open,
            shortcuts,
            Action::Filter,
        );
        let attention_count = self.total_attention_count();
        let attention_label = if attention_count > 0 {
            format!("Attention ({attention_count})")
        } else {
            "Attention".to_owned()
        };
        let attention_button = crate::interaction::tooltip(
            widget::button::custom(
                widget::row::with_children(vec![
                    widget::icon(Icon::Attention.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    design::caption(attention_label)
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center),
            )
            .id(widget::Id::new(ATTENTION_CONTROL_ID))
            .name("Filter agents needing attention")
            .class(control_style(self.attention_only, None))
            .padding([space::XXS, space::XS])
            .on_press_maybe((!modal_open).then_some(Action::ToggleAttention)),
            if self.attention_only {
                "Showing only agents needing attention"
            } else {
                "Show only agents needing attention"
            },
        );

        let mut controls: Vec<Element<'a, Action>> =
            vec![design::title("Agents").into(), filter, attention_button];

        let providers = self.available_providers();
        if providers.len() > 1 || self.provider.is_some() {
            for &provider in providers {
                let selected = self.provider == Some(provider);
                controls.push(crate::interaction::tooltip(
                    widget::button::custom(
                        widget::row::with_children(vec![
                            widget::icon(crate::ui_controls::provider_icon(provider))
                                .size(design::COMPACT_ICON_SIZE)
                                .into(),
                            design::caption(provider.label())
                                .wrapping(iced::widget::text::Wrapping::None)
                                .into(),
                        ])
                        .spacing(space::XXS)
                        .align_y(Alignment::Center),
                    )
                    .name(format!("Filter by {}", provider.label()))
                    .class(control_style(selected, None))
                    .padding([space::XXS, space::XS])
                    .on_press_maybe((!modal_open).then_some(Action::Provider(Some(provider)))),
                    if selected {
                        format!("Showing {} agents (click to show all)", provider.label())
                    } else {
                        format!("Filter to {} agents", provider.label())
                    },
                ));
            }
        }

        controls.push(
            crate::work_ui::layout_switch(Layout::Agents, self.offers_candidates()).map(|action| {
                match action {
                    crate::work_ui::Action::Layout(layout) => Action::Layout(layout),
                    _ => Action::Layout(Layout::Agents),
                }
            }),
        );

        widget::container(
            widget::row::with_children(controls)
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
        if self.directory.is_none() && self.read.0.error().is_none() {
            return widget::container(
                widget::row::with_children(vec![
                    crate::ui_controls::activity_spinner(16.0, design::activity_color),
                    design::body("Loading active agents…")
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        }

        if let Some(error) = self.read.0.error()
            && self.directory.is_none()
        {
            return crate::live_read::failed(
                "Agents couldn’t be read",
                error,
                self.retry(modal_open),
                daemon_health,
            )
            .into();
        }

        let Some(derived) = &self.derived else {
            return placeholder("No active agents")
                .icon(Icon::Agent.handle())
                .detail(
                    "Open a conversation or spawn an agent to inspect live lineages, pending approvals, and context rollups here.",
                )
                .into();
        };

        if !derived.has_any_sessions {
            return placeholder("No active agents")
                .icon(Icon::Agent.handle())
                .detail(
                    "Open a conversation or spawn an agent to inspect live lineages, pending approvals, and context rollups here.",
                )
                .into();
        }

        let topology = &derived.topology;
        if topology.total_sessions == 0 {
            let mut empty = vec![
                placeholder("No agents match")
                    .icon(Icon::Search.handle())
                    .detail("No live or exited sessions match the active filters.")
                    .into(),
            ];
            if self.has_active_filters() {
                empty.push(
                    widget::button::standard("Clear filters")
                        .on_press_maybe((!modal_open).then_some(Action::ClearFilters))
                        .into(),
                );
            }
            return widget::container(
                widget::column::with_children(empty)
                    .spacing(space::M)
                    .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        }

        let rollup = &derived.rollup;
        let costs = &derived.costs;
        let mut sections: Vec<Element<'a, Action>> = Vec::new();

        if let Some(error) = self.read.0.stale() {
            sections.push(self.error_banner(error, modal_open, daemon_health));
        }

        sections.push(self.summary_strip(
            topology,
            &rollup.totals,
            &costs.fleet,
            rollup.channels.len(),
        ));

        if !topology.approvals.is_empty() {
            sections.push(self.approvals_section(&topology.approvals, modal_open));
        }

        sections.push(self.lineage_section(topology, modal_open));

        if !rollup.projects.is_empty() {
            sections.push(self.rollups_section(&rollup.projects, costs));
        }

        if !rollup.channels.is_empty() {
            sections.push(self.channels_section(&rollup.channels, costs));
        }

        crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::container(
                    widget::column::with_children(sections)
                        .spacing(space::L)
                        .width(Length::Fill),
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
            design::base,
        )
    }

    /// Try again, while no read is in flight and no dialog is open.
    fn retry(&self, modal_open: bool) -> crate::live_read::Retry<Action> {
        crate::live_read::Retry::of(&self.read.0, (!modal_open).then_some(Action::Refresh))
    }

    fn error_banner<'a>(
        &self,
        error: &'a str,
        modal_open: bool,
        daemon_health: &'a crate::daemon_health::State,
    ) -> Element<'a, Action> {
        widget::container(crate::live_read::stale_notice(
            "the agents",
            self.read.0.read_ms(),
            crate::live_read::now_ms(),
            error,
            self.retry(modal_open),
            daemon_health,
        ))
        .padding([space::XS, space::S])
        .width(Length::Fill)
        .class(cosmic::theme::Container::Custom(Box::new(card_style)))
        .into()
    }

    fn summary_strip<'a>(
        &self,
        topology: &Topology,
        totals: &ScopeRollup,
        fleet_cost: &CostRollup,
        channel_count: usize,
    ) -> Element<'a, Action> {
        let mut chips: Vec<Element<'a, Action>> = Vec::new();

        if topology.active_sessions > 0 {
            chips.push(
                widget::row::with_children(vec![
                    crate::ui_controls::activity_spinner(12.0, design::activity_color),
                    design::caption(format!("{} active", topology.active_sessions))
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .into(),
            );
        } else {
            chips.push(
                design::caption("0 active")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if topology.waiting_sessions > 0 {
            chips.push(badge(
                format!("{} waiting", topology.waiting_sessions),
                Tone::Themed(design::warning_color),
            ));
        }

        if topology.pending_requests > 0 {
            chips.push(badge(
                format!(
                    "{} pending {}",
                    topology.pending_requests,
                    if topology.pending_requests == 1 {
                        "approval"
                    } else {
                        "approvals"
                    }
                ),
                Tone::Themed(design::warning_color),
            ));
        }

        if topology.rate_limited_sessions > 0 {
            chips.push(badge(
                format!("{} rate limited", topology.rate_limited_sessions),
                Tone::Themed(design::destructive_color),
            ));
        }

        if topology.background_sessions > 0 {
            chips.push(
                design::caption(format!(
                    "{} in the background",
                    topology.background_sessions
                ))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            );
        }

        if topology.scheduled_sessions > 0 {
            chips.push(
                design::caption(format!("{} scheduled", topology.scheduled_sessions))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if topology.idle_sessions > 0 {
            chips.push(
                design::caption(format!("{} idle", topology.idle_sessions))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if topology.exited_sessions > 0 {
            chips.push(
                design::caption(format!("{} exited", topology.exited_sessions))
                    .class(cosmic::theme::Text::Custom(design::faint_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if topology.delegated_agents > 0 {
            chips.push(
                design::caption(format!("{} delegated", topology.delegated_agents))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if totals.total_context_tokens > 0 {
            let context_label = match totals.max_context_fraction {
                Some(max_fraction) => format!(
                    "{} context (peak {}%)",
                    format_tokens(totals.total_context_tokens),
                    (max_fraction * 100.0).round() as u64
                ),
                None => format!("{} context", format_tokens(totals.total_context_tokens)),
            };
            chips.push(
                design::caption(context_label)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if totals.cold_cache_sessions > 0 {
            chips.push(badge(
                format!(
                    "{} cold cache ({})",
                    totals.cold_cache_sessions,
                    format_tokens(totals.cold_cache_tokens)
                ),
                Tone::Themed(design::warning_color),
            ));
        }

        if let Some(io_tokens) = fleet_cost.format_io_tokens() {
            chips.push(
                design::caption(io_tokens)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if let Some(spend) = fleet_cost.format_cost() {
            chips.push(
                design::caption(spend)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if channel_count > 0 {
            chips.push(
                design::caption(format!(
                    "{channel_count} {}",
                    if channel_count == 1 {
                        "channel"
                    } else {
                        "channels"
                    }
                ))
                .class(cosmic::theme::Text::Custom(design::faint_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            );
        }

        if !totals.accounts.is_empty() {
            chips.push(
                design::caption(format!(
                    "{} {}",
                    totals.accounts.len(),
                    if totals.accounts.len() == 1 {
                        "account"
                    } else {
                        "accounts"
                    }
                ))
                .class(cosmic::theme::Text::Custom(design::faint_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            );
        }

        widget::container(
            widget::row::with_children(chips)
                .spacing(space::M)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(space::XS),
        )
        .padding([space::S, space::M])
        .width(Length::Fill)
        .class(cosmic::theme::Container::Custom(Box::new(card_style)))
        .into()
    }

    fn approvals_section<'a>(
        &self,
        approvals: &[PendingApproval],
        modal_open: bool,
    ) -> Element<'a, Action> {
        let mut items: Vec<Element<'a, Action>> = vec![
            design::section_heading(format!("Pending approvals ({})", approvals.len())).into(),
        ];

        for approval in approvals {
            let title = approval
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| short_id(approval.session_id));

            let mut meta = Vec::new();
            if let Some(provider) = &approval.provider {
                meta.push(provider.clone());
            }
            if let Some(project) = &approval.project_name {
                meta.push(project.clone());
            }

            let mut row_items: Vec<Element<'a, Action>> = vec![
                widget::icon(Icon::Permission.handle())
                    .size(design::ROW_ICON_SIZE)
                    .into(),
                widget::column::with_children(vec![
                    design::body(title).into(),
                    design::caption(approval.summary.clone())
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .into(),
                ])
                .spacing(2)
                .width(Length::Fill)
                .into(),
            ];
            if !meta.is_empty() {
                row_items.push(
                    design::caption(meta.join(" · "))
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                );
            }

            let session_id = approval.session_id;
            items.push(
                widget::button::custom(
                    widget::row::with_children(row_items)
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                )
                .name(format!("Focus pending approval for {session_id}"))
                .class(control_style(false, None))
                .padding([space::XS, space::S])
                .width(Length::Fill)
                .on_press_maybe((!modal_open).then_some(Action::FocusSession(session_id)))
                .into(),
            );
        }

        widget::column::with_children(items)
            .spacing(space::XS)
            .width(Length::Fill)
            .into()
    }

    fn lineage_section<'a>(&self, topology: &Topology, modal_open: bool) -> Element<'a, Action> {
        let mut rows: Vec<Element<'a, Action>> = vec![
            widget::row::with_children(vec![
                design::section_heading("Lineage").into(),
                design::caption(format!(
                    "{} {}",
                    topology.total_sessions,
                    if topology.total_sessions == 1 {
                        "session"
                    } else {
                        "sessions"
                    }
                ))
                .class(cosmic::theme::Text::Custom(design::faint_text))
                .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        ];

        for root in &topology.roots {
            self.push_topology_node(root, 0, modal_open, &mut rows);
        }

        widget::column::with_children(rows)
            .spacing(space::XXS)
            .width(Length::Fill)
            .into()
    }

    fn push_topology_node<'a>(
        &self,
        node: &TopologyNode,
        depth: usize,
        modal_open: bool,
        out: &mut Vec<Element<'a, Action>>,
    ) {
        out.push(self.session_row(&node.member, depth, modal_open));
        for child in &node.children {
            self.push_topology_node(child, depth + 1, modal_open, out);
        }
    }

    fn session_row<'a>(
        &self,
        member: &Member,
        depth: usize,
        modal_open: bool,
    ) -> Element<'a, Action> {
        let glyph: Element<'a, Action> = if member.exited {
            widget::icon(Icon::Ended.handle())
                .size(design::ROW_ICON_SIZE)
                .into()
        } else if member.limit.is_some() {
            widget::icon(Icon::UsageLimit.handle())
                .size(design::ROW_ICON_SIZE)
                .into()
        } else if member.failure.is_some() {
            widget::icon(Icon::Error.handle())
                .size(design::ROW_ICON_SIZE)
                .into()
        } else {
            match member.session.state {
                ActivityState::Working => {
                    crate::sidebar::attention_mark(AttentionState::Working, 14)
                }
                ActivityState::Approval => {
                    crate::sidebar::attention_mark(AttentionState::Approval, design::ROW_ICON_SIZE)
                }
                ActivityState::Question => {
                    crate::sidebar::attention_mark(AttentionState::Question, design::ROW_ICON_SIZE)
                }
                ActivityState::Plan => {
                    crate::sidebar::attention_mark(AttentionState::Plan, design::ROW_ICON_SIZE)
                }
                ActivityState::Waiting => {
                    crate::sidebar::attention_mark(AttentionState::Waiting, design::ROW_ICON_SIZE)
                }
                ActivityState::Background | ActivityState::LeftRunning => {
                    crate::sidebar::attention_mark(
                        AttentionState::Background,
                        design::ROW_ICON_SIZE,
                    )
                }
                ActivityState::Idle | ActivityState::Scheduled | ActivityState::Unknown => {
                    match member.session.provider {
                        Some(provider) => widget::icon(crate::ui_controls::provider_icon(provider))
                            .size(design::ROW_ICON_SIZE)
                            .into(),
                        None => widget::icon(Icon::Terminal.handle())
                            .size(design::ROW_ICON_SIZE)
                            .into(),
                    }
                }
            }
        };

        let title = member
            .session
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| short_id(member.session.id));

        let mut heading_items: Vec<Element<'a, Action>> = vec![
            design::body(title.clone())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];

        if let Some(delegation) = &member.session.delegation {
            let state_label = match delegation.run_state {
                Some(DelegationState::Accepted) => "delegated · queued",
                Some(DelegationState::Running) => "delegated · running",
                Some(DelegationState::Waiting) => "delegated · waiting",
                Some(DelegationState::Succeeded) => "delegated · done",
                Some(DelegationState::Failed) => "delegated · failed",
                Some(DelegationState::Cancelled) => "delegated · cancelled",
                Some(DelegationState::Interrupted) => "delegated · interrupted",
                None => "delegated",
            };
            heading_items.push(
                design::caption(state_label)
                    .class(cosmic::theme::Text::Custom(design::faint_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        if let Some(request) = &member.request
            && !member.exited
        {
            heading_items.push(badge(
                request.summary.clone(),
                Tone::Themed(design::warning_color),
            ));
        } else if member.limit.is_some() && !member.exited {
            heading_items.push(badge(
                "rate limited",
                Tone::Themed(design::destructive_color),
            ));
        } else if let Some(failure) = &member.failure
            && !member.exited
        {
            heading_items.push(badge(
                truncate_label(failure, 40),
                Tone::Themed(design::destructive_color),
            ));
        }

        if !member.exited
            && let Some(cold_tokens) = member.cold_context(self.now_ms)
        {
            heading_items.push(badge(
                format!("cold cache · {}", format_tokens(cold_tokens)),
                Tone::Themed(design::warning_color),
            ));
        }

        let mut subtitle_parts: Vec<String> = Vec::new();
        if let Some(provider) = member.session.provider {
            subtitle_parts.push(provider.label().to_owned());
        }
        if let Some(account) = &member.account {
            let label = account
                .label
                .as_deref()
                .filter(|l| !l.trim().is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| account.id.to_string());
            subtitle_parts.push(label);
        }
        if let Some(project) = &member.session.project_name {
            subtitle_parts.push(project.clone());
        }
        if let Some(worktree) = &member.session.worktree
            && let Some(name) = worktree.file_name().and_then(|n| n.to_str())
            && member.session.project_name.as_deref() != Some(name)
        {
            subtitle_parts.push(name.to_owned());
        }
        subtitle_parts.push(state_label(member).to_owned());

        let text_col = widget::column::with_children(vec![
            widget::row::with_children(heading_items)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
            design::caption(subtitle_parts.join(" · "))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ])
        .spacing(2)
        .width(Length::Fill);

        let mut row_items: Vec<Element<'a, Action>> = Vec::new();
        if depth > 0 {
            let indent = (depth as f32 - 1.0) * DEPTH_INDENT;
            if indent > 0.0 {
                row_items.push(widget::Space::new().width(indent).into());
            }
            row_items.push(
                design::caption("└─")
                    .class(cosmic::theme::Text::Custom(design::faint_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        row_items.push(glyph);
        row_items.push(text_col.into());

        let mut right_parts = Vec::new();
        if let Some(context) = &member.context {
            let label = match context.used_fraction() {
                Some(fraction) => format!(
                    "{} ({}%)",
                    format_tokens(context.tokens),
                    (fraction * 100.0).round() as u64
                ),
                None => format_tokens(context.tokens),
            };
            right_parts.push(label);
        }
        if let Some(usage) = self.session_usage.get(&member.session.id) {
            let mut single = CostRollup::default();
            single.observe(usage);
            if let Some(cost) = single.format_cost() {
                right_parts.push(cost);
            }
        }
        if !right_parts.is_empty() {
            row_items.push(
                design::caption(right_parts.join(" · "))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }

        let session_id = member.session.id;
        widget::button::custom(
            widget::row::with_children(row_items)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .name(format!("Focus agent {title}"))
        .class(control_style(false, None))
        .padding([space::XS, space::S])
        .width(Length::Fill)
        .on_press_maybe((!modal_open).then_some(Action::FocusSession(session_id)))
        .into()
    }

    fn rollups_section<'a>(
        &self,
        projects: &[ProjectRollup],
        costs: &CostBreakdown,
    ) -> Element<'a, Action> {
        let mut items: Vec<Element<'a, Action>> =
            vec![design::section_heading("Rollups by project").into()];

        for project in projects {
            items.push(self.project_rollup_card(project, costs));
        }

        widget::column::with_children(items)
            .spacing(space::S)
            .width(Length::Fill)
            .into()
    }

    fn project_rollup_card<'a>(
        &self,
        project: &ProjectRollup,
        costs: &CostBreakdown,
    ) -> Element<'a, Action> {
        let project_cost = costs.projects.get(&project.project);
        let mut lines: Vec<Element<'a, Action>> = vec![
            widget::row::with_children(vec![
                widget::icon(Icon::Folder.handle())
                    .size(design::ROW_ICON_SIZE)
                    .into(),
                design::heading(project.project_name.clone())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .width(Length::Fill)
                    .into(),
                design::caption(format_scope_summary(&project.rollup, project_cost))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        ];

        for worktree in &project.worktrees {
            let wt_cost = costs
                .worktrees
                .get(&(project.project.clone(), worktree.path.clone()));
            lines.push(self.worktree_rollup_row(worktree, wt_cost));
        }

        widget::container(
            widget::column::with_children(lines)
                .spacing(space::XS)
                .width(Length::Fill),
        )
        .padding([space::S, space::M])
        .width(Length::Fill)
        .class(cosmic::theme::Container::Custom(Box::new(card_style)))
        .into()
    }

    fn worktree_rollup_row<'a>(
        &self,
        worktree: &WorktreeRollup,
        cost: Option<&CostRollup>,
    ) -> Element<'a, Action> {
        let label = worktree
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| crate::ui_controls::display_path(&worktree.path).into_owned());

        widget::container(
            widget::row::with_children(vec![
                widget::icon(Icon::Worktree.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                design::caption(label)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .width(Length::Fill)
                    .into(),
                design::caption(format_scope_summary(&worktree.rollup, cost))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        )
        .padding(Padding::ZERO.left(space::M))
        .width(Length::Fill)
        .into()
    }

    fn channels_section<'a>(
        &self,
        channels: &[ChannelRollup],
        costs: &CostBreakdown,
    ) -> Element<'a, Action> {
        let mut rows: Vec<Element<'a, Action>> = vec![design::section_heading("Channels").into()];

        for channel in channels {
            let short = short_display(&channel.channel);
            let repo_label = channel
                .repository
                .as_deref()
                .and_then(repository_display_name)
                .map(|name| format!("{name} · {short}"))
                .unwrap_or(short);
            let channel_cost = costs.channels.get(&channel.channel);

            rows.push(
                widget::container(
                    widget::row::with_children(vec![
                        widget::icon(Icon::Channel.handle())
                            .size(design::COMPACT_ICON_SIZE)
                            .into(),
                        design::caption(repo_label)
                            .wrapping(iced::widget::text::Wrapping::None)
                            .width(Length::Fill)
                            .into(),
                        design::caption(format_scope_summary(&channel.rollup, channel_cost))
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .wrapping(iced::widget::text::Wrapping::None)
                            .into(),
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                )
                .padding([space::XS, space::M])
                .width(Length::Fill)
                .class(cosmic::theme::Container::Custom(Box::new(card_style)))
                .into(),
            );
        }

        widget::column::with_children(rows)
            .spacing(space::XS)
            .width(Length::Fill)
            .into()
    }
}

#[derive(Debug, Default)]
struct CostBreakdown {
    fleet: CostRollup,
    projects: BTreeMap<Option<PathBuf>, CostRollup>,
    worktrees: BTreeMap<(Option<PathBuf>, PathBuf), CostRollup>,
    channels: BTreeMap<ChannelId, CostRollup>,
}

impl CostBreakdown {
    fn from_sessions(sessions: &Sessions, usage_map: &HashMap<TerminalId, SessionUsage>) -> Self {
        let mut breakdown = Self::default();
        let mut seen = BTreeSet::new();
        for member in sessions.caller.iter().chain(&sessions.sessions) {
            if !seen.insert(member.session.id) {
                continue;
            }
            let Some(usage) = usage_map.get(&member.session.id) else {
                continue;
            };
            breakdown.fleet.observe(usage);
            breakdown
                .projects
                .entry(member.session.project.clone())
                .or_default()
                .observe(usage);
            if let Some(worktree) = member
                .session
                .worktree
                .clone()
                .or_else(|| member.session.directory.clone())
            {
                breakdown
                    .worktrees
                    .entry((member.session.project.clone(), worktree))
                    .or_default()
                    .observe(usage);
            }
            if let Some(channel) = member.session.channel {
                breakdown
                    .channels
                    .entry(channel)
                    .or_default()
                    .observe(usage);
            }
        }
        breakdown
    }
}

fn card_style(theme: &Theme) -> widget::container::Style {
    widget::container::Style {
        background: Some(Background::Color(design::raised(theme))),
        border: Border {
            color: design::hairline(theme),
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    }
}

fn member_matches_query(member: &Member, folded_query: &str) -> bool {
    let matches = |value: &str| crate::sidebar::fold_query(value).contains(folded_query);
    if member.session.title.as_deref().is_some_and(matches) {
        return true;
    }
    if member.session.project_name.as_deref().is_some_and(matches) {
        return true;
    }
    if member
        .session
        .worktree
        .as_deref()
        .and_then(|p| p.to_str())
        .is_some_and(matches)
    {
        return true;
    }
    if member
        .session
        .provider
        .is_some_and(|p| matches(p.label()) || matches(p.executable()))
    {
        return true;
    }
    if member
        .account
        .as_ref()
        .and_then(|a| a.label.as_deref())
        .is_some_and(matches)
    {
        return true;
    }
    if member.request.as_ref().is_some_and(|r| matches(&r.summary)) {
        return true;
    }
    matches(&member.session.id.to_string())
}

fn state_label(member: &Member) -> &'static str {
    if member.exited {
        return "exited";
    }
    if member.limit.is_some() {
        return "rate limited";
    }
    if member.failure.is_some() {
        return "failed";
    }
    match member.session.state {
        ActivityState::Working => "working",
        ActivityState::Approval => "waiting for approval",
        ActivityState::Question => "waiting for answer",
        ActivityState::Plan => "waiting for plan review",
        ActivityState::Waiting => "waiting",
        ActivityState::Background | ActivityState::LeftRunning => {
            "running something in the background"
        }
        ActivityState::Scheduled => "runs again by itself",
        ActivityState::Idle | ActivityState::Unknown => "idle",
    }
}

fn short_id(id: TerminalId) -> String {
    short_display(&id)
}

fn short_display(value: &impl std::fmt::Display) -> String {
    value.to_string().chars().take(8).collect()
}

/// Extracts a human-readable repository name from a repository path or `.git`
/// directory (e.g., `/home/user/demo/.git` → `"demo"`).
fn repository_display_name(path: &std::path::Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    if name == ".git" {
        return path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|parent| parent.to_str())
            .filter(|parent| !parent.is_empty());
    }
    (!name.is_empty()).then_some(name)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_compact_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats a token count concisely (`950 tok`, `42.5k tok`, `1.2M tok`).
pub fn format_tokens(tokens: u64) -> String {
    format!("{} tok", format_compact_count(tokens))
}

fn format_scope_summary(rollup: &ScopeRollup, cost: Option<&CostRollup>) -> String {
    let mut parts = Vec::new();
    if rollup.active_sessions > 0 {
        parts.push(format!("{} active", rollup.active_sessions));
    }
    if rollup.waiting_sessions > 0 {
        parts.push(format!("{} waiting", rollup.waiting_sessions));
    }
    if rollup.background_sessions > 0 {
        parts.push(format!("{} in the background", rollup.background_sessions));
    }
    if rollup.scheduled_sessions > 0 {
        parts.push(format!("{} scheduled", rollup.scheduled_sessions));
    }
    if rollup.idle_sessions > 0 {
        parts.push(format!("{} idle", rollup.idle_sessions));
    }
    if parts.is_empty() {
        parts.push(format!(
            "{} {}",
            rollup.total_sessions,
            if rollup.total_sessions == 1 {
                "session"
            } else {
                "sessions"
            }
        ));
    }
    if rollup.total_context_tokens > 0 {
        let mut ctx = format_tokens(rollup.total_context_tokens);
        if let Some(max_fraction) = rollup.max_context_fraction {
            ctx.push_str(&format!(" ({}%)", (max_fraction * 100.0).round() as u64));
        }
        parts.push(ctx);
    }
    if rollup.cold_cache_sessions > 0 {
        parts.push(format!("{} cold", rollup.cold_cache_sessions));
    }
    if let Some(spend) = cost.and_then(CostRollup::format_cost) {
        parts.push(spend);
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{
        agent_execution::{
            Lineage,
            directory::{
                ContextUsage, Delegation, Entry, Owner, Relation, Scope, SessionAccount, Surface,
            },
        },
        chat::{RequestKind, RequestSummary},
        model::AgentId,
    };

    use super::*;

    fn sample_member(
        title: &str,
        provider: Provider,
        state: ActivityState,
        parent: Option<Lineage>,
    ) -> Member {
        let id = TerminalId::new();
        Member {
            session: Entry {
                id,
                surface: Surface::Chat,
                provider: Some(provider),
                title: Some(title.to_owned()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state,
                directory: Some(PathBuf::from("/repo/worktree")),
                worktree: Some(PathBuf::from("/repo/worktree")),
                project: Some(PathBuf::from("/repo")),
                project_name: Some("cagents".to_owned()),
                delegation: parent.map(|parent_lineage| Delegation {
                    agent: AgentId::new(),
                    owner: Owner::Session(parent_lineage),
                    run: None,
                    run_state: Some(DelegationState::Running),
                }),
                relation: Relation::Peer,
                lineage: Lineage(id),
            },
            exited: false,
            failure: None,
            active_at: Some(1_000),
            limit: None,
            account: Some(SessionAccount {
                id: "claude/system".parse().unwrap(),
                label: Some("work".to_owned()),
                status: None,
                remaining: Vec::new(),
                observed_at: None,
                ordinary_usage_allowed: Some(true),
                stale: false,
            }),
            cache: None,
            context: Some(ContextUsage {
                tokens: 42_500,
                budget: Some(200_000),
            }),
            request: None,
            background: None,
        }
    }

    #[test]
    fn filters_by_attention_provider_and_query_and_clears() {
        let root = sample_member(
            "Coordinator",
            Provider::Claude,
            ActivityState::Working,
            None,
        );
        let mut child = sample_member(
            "Review worker",
            Provider::Codex,
            ActivityState::Approval,
            Some(root.session.lineage),
        );
        child.request = Some(RequestSummary {
            kind: RequestKind::Approval,
            summary: "Allow cargo test".to_owned(),
            id: String::new(),
            token: String::new(),
            quick: Vec::new(),
        });
        let child_id = child.session.id;

        let mut state = State::default();
        state.set_directory(
            Sessions {
                scope: Scope::All,
                caller: None,
                sessions: vec![root, child],
            },
            2_000,
        );

        assert_eq!(state.total_attention_count(), 1);
        assert_eq!(
            state.available_providers(),
            vec![Provider::Claude, Provider::Codex]
        );

        state.update(Action::ToggleAttention);
        let filtered = state.filtered_directory().unwrap();
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session.id, child_id);

        state.update(Action::Provider(Some(Provider::Claude)));
        assert!(state.filtered_directory().unwrap().sessions.is_empty());

        state.update(Action::ClearFilters);
        assert!(!state.has_active_filters());
        assert_eq!(state.filtered_directory().unwrap().sessions.len(), 2);
    }

    fn loaded(ticket: Ticket) -> Action {
        Action::Loaded {
            ticket,
            result: Ok(Box::new((
                Sessions {
                    scope: Scope::All,
                    caller: None,
                    sessions: Vec::new(),
                },
                5_000,
            ))),
        }
    }

    #[test]
    fn overlapping_reads_are_one_and_try_again_waits_for_it() {
        let mut state = State::default();
        let first = state
            .begin_fetch()
            .expect("the view coming on screen reads");
        assert_eq!(state.update(Action::Refresh), None);
        assert_eq!(state.update(Action::Due), None);
        state.update(loaded(first));
        assert!(state.directory.is_some());
        // A second answer to the same read changes nothing.
        state.update(Action::Loaded {
            ticket: first,
            result: Err("late".into()),
        });
        assert_eq!(state.read.0.error(), None);
    }

    #[test]
    fn a_failed_read_keeps_the_directory_and_backs_off() {
        let mut state = State::default();
        let first = state.begin_fetch().unwrap();
        state.update(loaded(first));
        let Some(Effect::Fetch(second)) = state.update(Action::Refresh) else {
            panic!("Try again reads");
        };
        state.update(Action::Loaded {
            ticket: second,
            result: Err("The daemon isn't running".into()),
        });
        assert!(state.directory.is_some(), "the last good directory stays");
        assert_eq!(state.read.0.stale(), Some("The daemon isn't running"));
        // Not read again at the 3 s cadence while it fails, but a daemon
        // that answers again is read at once.
        assert_eq!(state.update(Action::Due), None);
        state.owe();
        let Some(Effect::Fetch(third)) = state.update(Action::Due) else {
            panic!("an owed read is due at once");
        };
        state.update(loaded(third));
        assert_eq!(state.read.0.stale(), None);
    }

    #[test]
    fn an_answer_from_before_a_reset_is_dropped() {
        let mut state = State::default();
        let first = state.begin_fetch().unwrap();
        state.reset();
        state.update(loaded(first));
        assert!(state.directory.is_none());
    }

    #[test]
    fn formats_tokens_concisely() {
        assert_eq!(format_tokens(0), "0 tok");
        assert_eq!(format_tokens(950), "950 tok");
        assert_eq!(format_tokens(42_500), "42.5k tok");
        assert_eq!(format_tokens(1_250_000), "1.2M tok");
    }

    #[test]
    fn repository_display_name_strips_dot_git_component() {
        assert_eq!(
            repository_display_name(std::path::Path::new("/home/user/demo/.git")),
            Some("demo")
        );
        assert_eq!(
            repository_display_name(std::path::Path::new("/home/user/demo")),
            Some("demo")
        );
    }

    #[test]
    fn cost_rollup_keeps_reported_and_estimated_separate() {
        let mut reported = CostRollup::default();
        reported.observe(&SessionUsage {
            input_tokens: 12_400,
            output_tokens: 3_100,
            cost_microusd: Some(180_000),
            cost_estimate: None,
        });
        assert_eq!(reported.format_cost().as_deref(), Some("$0.18"));
        assert_eq!(
            reported.format_io_tokens().as_deref(),
            Some("12.4k in / 3.1k out")
        );

        let mut estimated = CostRollup::default();
        estimated.observe(&SessionUsage {
            input_tokens: 5_000,
            output_tokens: 800,
            cost_microusd: None,
            cost_estimate: Some(CostEstimate {
                microusd: 450_000,
                partial: true,
            }),
        });
        assert_eq!(
            estimated.format_cost().as_deref(),
            Some("$0.45 est. · observed")
        );

        let mut mixed = reported;
        mixed.observe(&SessionUsage {
            input_tokens: 2_000,
            output_tokens: 400,
            cost_microusd: None,
            cost_estimate: Some(CostEstimate {
                microusd: 5_000,
                partial: false,
            }),
        });
        assert_eq!(mixed.format_cost().as_deref(), Some("$0.18 + <$0.01 est."));
    }

    #[test]
    fn cost_breakdown_aggregates_by_project_worktree_and_channel() {
        let channel_a = ChannelId::new();
        let mut first = sample_member("Lead", Provider::Claude, ActivityState::Working, None);
        first.session.channel = Some(channel_a);
        let mut second = sample_member(
            "Worker",
            Provider::Codex,
            ActivityState::Idle,
            Some(first.session.lineage),
        );
        second.session.worktree = Some(PathBuf::from("/repo/wt-2"));
        second.session.channel = Some(channel_a);

        let mut usage = HashMap::new();
        usage.insert(
            first.session.id,
            SessionUsage {
                input_tokens: 10_000,
                output_tokens: 2_000,
                cost_microusd: Some(250_000),
                cost_estimate: None,
            },
        );
        usage.insert(
            second.session.id,
            SessionUsage {
                input_tokens: 4_000,
                output_tokens: 1_000,
                cost_microusd: None,
                cost_estimate: Some(CostEstimate {
                    microusd: 120_000,
                    partial: false,
                }),
            },
        );

        let sessions = Sessions {
            scope: Scope::All,
            caller: None,
            sessions: vec![first, second],
        };
        let breakdown = CostBreakdown::from_sessions(&sessions, &usage);
        assert_eq!(
            breakdown.fleet.format_cost().as_deref(),
            Some("$0.25 + $0.12 est.")
        );
        assert_eq!(
            breakdown.fleet.format_io_tokens().as_deref(),
            Some("14.0k in / 3.0k out")
        );
        assert_eq!(
            breakdown
                .projects
                .get(&Some(PathBuf::from("/repo")))
                .and_then(CostRollup::format_cost)
                .as_deref(),
            Some("$0.25 + $0.12 est.")
        );
        assert_eq!(
            breakdown
                .worktrees
                .get(&(Some(PathBuf::from("/repo")), PathBuf::from("/repo/wt-2")))
                .and_then(CostRollup::format_cost)
                .as_deref(),
            Some("$0.12 est.")
        );
        assert_eq!(
            breakdown
                .channels
                .get(&channel_a)
                .and_then(CostRollup::format_cost)
                .as_deref(),
            Some("$0.25 + $0.12 est.")
        );
    }

    #[test]
    fn view_reuses_cached_topology_without_rebuilding_or_cloning() {
        let mut state = State::default();
        let first = sample_member("Alpha", Provider::Claude, ActivityState::Working, None);
        let second = sample_member("Beta", Provider::Codex, ActivityState::Idle, None);
        let id = first.session.id;
        state.set_directory(
            Sessions {
                scope: Scope::All,
                caller: None,
                sessions: vec![first, second],
            },
            1_000,
        );
        // Built exactly once on directory load, with no filtered clone needed.
        assert_eq!(state.topology_builds, 1);
        assert!(state.derived.as_ref().unwrap().filtered.is_none());

        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let _ = state.view(false, &shortcuts, &crate::daemon_health::State::Responsive);
        let _ = state.view(false, &shortcuts, &crate::daemon_health::State::Responsive);
        assert_eq!(
            state.topology_builds, 1,
            "repeated view() calls must not rebuild topology"
        );

        // Periodic ticks and usage updates refresh only rollup/costs, never topology.
        state.update(Action::Tick(2_000));
        assert_eq!(state.topology_builds, 1);
        state.set_session_usage(HashMap::from([(
            id,
            SessionUsage {
                input_tokens: 1_000,
                output_tokens: 200,
                cost_microusd: Some(50_000),
                cost_estimate: None,
            },
        )]));
        assert_eq!(state.topology_builds, 1);
        assert_eq!(
            state
                .derived
                .as_ref()
                .unwrap()
                .costs
                .fleet
                .reported_microusd,
            50_000
        );

        // Changing a filter rebuilds once and caches the filtered directory.
        state.update(Action::Provider(Some(Provider::Claude)));
        assert_eq!(state.topology_builds, 2);
        assert_eq!(state.derived.as_ref().unwrap().topology.total_sessions, 1);
        let _ = state.view(false, &shortcuts, &crate::daemon_health::State::Responsive);
        assert_eq!(state.topology_builds, 2);

        // Clearing filters drops the filtered clone and restores the full topology.
        state.update(Action::ClearFilters);
        assert_eq!(state.topology_builds, 3);
        assert!(state.derived.as_ref().unwrap().filtered.is_none());
        assert_eq!(state.derived.as_ref().unwrap().topology.total_sessions, 2);
    }
}
