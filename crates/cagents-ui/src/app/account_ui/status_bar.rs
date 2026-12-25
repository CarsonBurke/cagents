//! The bar along the bottom of the window, and its accounts popup.
//!
//! The bar speaks up when an agent's main weekly allowance runs low (or an
//! account needs sign-in). It names the account the agent in front runs on
//! when its main week is low or the reader chose rows for its provider, then
//! any other account in use whose main week is low. What a chat in view says
//! already it leaves out. Every other account, and every other figure, is in
//! the popup.

use super::*;
use crate::app::chat_ui::limit_wait::SaidOut;

/// Between two accounts in the bar.
const RULE_HEIGHT: f32 = 12.0;
/// How many agent panes the bar remembers having been in front.
const RECENT_AGENTS: usize = 8;

/// The accounts the bar names.
struct BarAccounts<'a> {
    /// The one the agent in front runs on, where that is nearly out or the
    /// reader chose figures of its agent for the bar.
    current: Option<&'a AccountState>,
    /// The others in use that can't, or soon can't, take work, the most
    /// urgent first.
    low: Vec<&'a AccountState>,
}

/// One account as the bar draws it.
struct Segment {
    provider: Provider,
    /// The agent's name, where the account's own does not say it.
    agent: Option<&'static str>,
    name: String,
    /// What it has left, or nothing where nobody reported it.
    figures: Vec<Chip>,
}

/// How much of the bar's accounts is said, from everything to the least
/// that still names them.
#[derive(Clone, Copy)]
struct Detail {
    /// When an account with plenty left resets.
    healthy_reset: bool,
    /// When an account that is nearly out resets.
    low_reset: bool,
    agent: bool,
    name: Option<usize>,
}

const DETAILS: [Detail; 5] = {
    let full = Detail {
        healthy_reset: true,
        low_reset: true,
        agent: true,
        name: None,
    };
    let short = Detail {
        healthy_reset: false,
        ..full
    };
    let nameless = Detail {
        agent: false,
        ..short
    };
    let narrow = Detail {
        name: Some(SHORT_NAME),
        ..nameless
    };
    [
        full,
        short,
        nameless,
        narrow,
        Detail {
            low_reset: false,
            name: Some(SHORTEST_NAME),
            ..narrow
        },
    ]
};

impl Segment {
    /// The whole segment as one line.
    fn words(&self) -> String {
        self.agent
            .into_iter()
            .map(Cow::from)
            .chain([Cow::from(self.name.as_str())])
            .chain(self.figures.iter().map(Chip::words))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn view<'a>(&self, detail: Detail) -> Element<'a, Message> {
        let mut items: Vec<Element<'a, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(self.provider))
                .size(CHIP_ICON_SIZE)
                .into(),
        ];
        if let Some(agent) = self.agent.filter(|_| detail.agent) {
            items.push(
                one_line(agent)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        // An address's domain often tells two logins apart, so a name gives
        // way in the middle.
        let name = crate::ui_controls::FadeText::caption(self.name.clone())
            .edge(crate::ui_controls::FadeEdge::Middle);
        items.push(match detail.name {
            Some(limit) => name.limit(limit).into(),
            None => name.into(),
        });
        for figure in &self.figures {
            if let Some(fraction) = figure.usage_fraction {
                items.push(crate::ui_controls::budget_radial_toned(
                    fraction,
                    figure.tone.ring_tone(),
                ));
            }
            let when = if figure.tone.warns() {
                detail.low_reset
            } else {
                detail.healthy_reset
            };
            let words = if when {
                figure.words().into_owned()
            } else {
                figure.text.clone()
            };
            items.push(one_line(words).class(figure.tone.alert_class()).into());
        }
        widget::row::with_children(items)
            .spacing(design::GRID_UNIT * 1.5)
            .align_y(Alignment::Center)
            .into()
    }
}

fn one_line<'a>(
    text: impl Into<Cow<'a, str>> + 'a,
) -> cosmic::iced::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    design::caption(text).wrapping(cosmic::iced::widget::text::Wrapping::None)
}

/// Whether `account` belongs in "Running low" (its main week runs low or is
/// spent, its provider refuses work beyond what the meters explain, or it
/// needs signing in) and its sort key within that group. The shorter limit
/// never moves an account or puts it in "Running low".
fn account_attention(account: &AccountState, now: Millis) -> (bool, bool, (u8, f32)) {
    let Some(snapshot) = &account.usage().snapshot else {
        return (false, false, (3, 0.0));
    };
    if snapshot.status == UsageStatus::NeedsLogin {
        return (true, false, (0, -1.0));
    }
    if snapshot.status == UsageStatus::Unavailable || account.usage().failure.is_some() {
        return (false, false, (3, 0.0));
    }
    let summary = snapshot.summary(now);
    if !summary.needs_attention {
        return (false, false, (3, 0.0));
    }
    let lead_tone = if summary.limited_beyond {
        if is_stale(snapshot, now) {
            ChipTone::Stale
        } else if summary.lead.is_some() {
            ChipTone::Exhausted
        } else {
            ChipTone::Attention
        }
    } else {
        summary
            .lead
            .map_or(ChipTone::Stale, |window| account.usage_tone(window, now))
    };
    let warns = lead_tone.warns();
    let exhausted = lead_tone == ChipTone::Exhausted;
    let lead_used = summary.lead.map_or(1.0, |window| window.used);
    let lead_group = match lead_tone {
        ChipTone::Attention => 0,
        ChipTone::Exhausted => 1,
        ChipTone::Low => 2,
        ChipTone::Current | ChipTone::Stale => 3,
    };
    (warns, exhausted, (lead_group, -lead_used))
}

impl Cagents {
    /// The bar along the bottom of the window, or None while it is hidden.
    pub(in crate::app) fn status_bar(&self) -> Option<Element<'_, Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        // In a narrow window the accounts make way for an answer.
        let accounts = (!self.answer_takes_figures()).then(|| self.status_bar_accounts());
        let lead = widget::row::with_children(
            accounts
                .into_iter()
                .chain([self.notice_row()])
                .collect::<Vec<_>>(),
        )
        .spacing(space::S)
        .align_y(Alignment::Center);
        // Its controls keep their place and their words at every width; the
        // accounts say less instead.
        let bar = widget::container(crate::ui_controls::trailing(
            lead,
            self.status_bar_device(),
            space::S,
        ))
        .width(Length::Fill)
        .height(STATUS_BAR_HEIGHT - design::BORDER_WIDTH)
        // The rule above runs to the window edge; the trailing control stays
        // out of the resize border.
        .padding(Padding {
            right: space::S + self.trailing_edge_inset(),
            ..Padding::from([0.0, space::S])
        })
        .align_y(Alignment::Center);
        Some(
            widget::column::with_children(vec![design::horizontal_rule(), bar.into()])
                .width(Length::Fill)
                .into(),
        )
    }

    /// The bar's trailing end: how loaded the device is, the phones
    /// connected to it, and which device this window works on.
    fn status_bar_device(&self) -> Element<'_, Message> {
        widget::row::with_children(vec![
            self.device_load_status(),
            self.phone_status_control(),
            self.device_status_control(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    }

    /// The accounts the bar's popup lists: those of every agent turned on.
    pub(super) fn popup_accounts(&self) -> impl Iterator<Item = &AccountState> {
        let state: &State = &self.account_ui;
        Account::REPORTED
            .into_iter()
            .filter(move |provider| state.uses(*provider))
            .flat_map(move |provider| state.of(provider))
            .filter(move |account| state.shown_in_switcher(account))
    }

    /// Notes the agent in front, once an update has settled which that is.
    pub(in crate::app) fn note_agent_in_front(&mut self) {
        let Some(card) = self
            .remembered_focus()
            .filter(|card| self.agent_launch(*card).is_some())
        else {
            return;
        };
        if self.input_focus.recent_agents.first() == Some(&card) {
            return;
        }
        let recent = &mut self.input_focus.recent_agents;
        recent.retain(|known| *known != card);
        recent.insert(0, card);
        recent.truncate(RECENT_AGENTS);
    }

    /// The agent an open pane runs and how it was launched: a chat's, or a
    /// terminal's that runs an agent's own CLI.
    fn agent_launch(&self, card: CardId) -> Option<(Provider, &LaunchRecipe)> {
        if self.unnamed_agent(card).is_some() {
            // Nothing says yet which agent, or whose account, it runs.
            return None;
        }
        // A chat's own session moves to another account before the saved
        // pane does.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) {
            let launch = &runtime.session.launch;
            return Some((launch.provider, &launch.recipe));
        }
        self.card_state(card)
            .filter(|state| state.existence.is_open())
            .and_then(|state| saved_launch(&state.kind))
    }

    /// The account the pane's agent runs on, if it is one cagents knows and
    /// the agent is turned on.
    fn agent_account(&self, card: CardId) -> Option<&AccountState> {
        let (provider, recipe) = self.agent_launch(card)?;
        self.launched_account(provider, recipe)
    }

    fn launched_account(&self, provider: Provider, recipe: &LaunchRecipe) -> Option<&AccountState> {
        self.account_ui
            .uses(provider)
            .then(|| self.running_account(provider, recipe))
            .flatten()
            .and_then(|choice| self.account_ui.account(&choice.id))
    }

    /// Opens the bar's popup on the account `card` runs on, or on all of
    /// them where that isn't known; dismissing it returns the keyboard to the
    /// pane. `None` while the bar is hidden.
    pub(in crate::app) fn show_account_of(&mut self, card: CardId) -> Option<Task<Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        let account = self.agent_account(card).map(|account| account.id.clone());
        let task = self.dispatch(Message::AccountUi(match account {
            Some(id) => Action::Popover(Some(id)),
            None => Action::AccountList,
        }));
        self.chrome_ui
            .note_opened_for(chrome_ui::Popup::Accounts, card);
        Some(task)
    }

    /// The agent pane the bar speaks for: the one in front, else the last
    /// that was, else the first in sight.
    fn agent_in_front(&self) -> Option<CardId> {
        self.remembered_focus()
            .into_iter()
            .chain(
                self.input_focus
                    .recent_agents
                    .iter()
                    .copied()
                    .filter(|card| self.workspace.visibility(*card).is_some()),
            )
            .chain(self.panes_in_view())
            .find(|card| self.agent_launch(*card).is_some())
    }

    fn panes_in_view(&self) -> impl Iterator<Item = CardId> + '_ {
        self.workspace
            .shown()
            .filter(|card| self.workspace.visibility(*card) == Some(VisibilityClass::Visible))
    }

    /// Those of `accounts` that no chat in view says are out of usage.
    fn not_said_out<'a>(&self, accounts: Vec<&'a AccountState>) -> Vec<&'a AccountState> {
        let said: Vec<_> = self
            .panes_in_view()
            .filter_map(|card| match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => Some((
                    runtime.said_out_of_usage()?,
                    runtime.session.launch.provider,
                    self.agent_account(card),
                )),
                _ => None,
            })
            .collect();
        if said.is_empty() {
            return accounts;
        }
        let now = self.account_ui.now_ms;
        accounts
            .into_iter()
            .filter(|account| {
                !self.account_exhausted(account, now)
                    || !said.iter().any(|(out, provider, own)| match out {
                        SaidOut::Every => *provider == account.account.provider,
                        SaidOut::Own => {
                            own.is_some_and(|own| own.id == account.id || same_login(own, account))
                        }
                    })
            })
            .collect()
    }

    /// Whether the composer of a chat in view names `account`, and no chat
    /// in view speaks of another account of the same agent, which the
    /// agent's name alone could then mean as well.
    fn only_one_named_in_view(&self, account: &AccountState) -> bool {
        let mut named = false;
        for card in self.panes_in_view() {
            let Some(shown) = self.agent_account(card) else {
                continue;
            };
            let names = self.composer_names_account(card);
            if shown.id == account.id {
                named |= names;
            } else if shown.account.provider == account.account.provider
                && (names || self.limit_line_shown(card))
            {
                return false;
            }
        }
        named
    }

    /// Whether `account` belongs in "Running low": its main week is low or
    /// spent, its provider refuses work beyond its meters, or it needs sign-in.
    /// Never because a shorter limit or special allowance ran out.
    fn account_warns(&self, account: &AccountState, now: Millis) -> bool {
        account_attention(account, now).0
    }

    /// Whether `account`'s main week is spent (or limited beyond its meters).
    fn account_exhausted(&self, account: &AccountState, now: Millis) -> bool {
        account_attention(account, now).1
    }

    /// The accounts in use that can't, or soon can't, take work, the most
    /// urgent first and each login once. One nothing runs or starts on is no
    /// concern of the reader's: the popup still shows it.
    fn low_accounts_in_use(&self) -> Vec<&AccountState> {
        let now = self.account_ui.now_ms;
        let mut low: Vec<_> = self
            .popup_accounts()
            .filter_map(|account| {
                let (warns, _, order) = account_attention(account, now);
                warns.then_some((order, account))
            })
            .collect();
        if low.is_empty() {
            return Vec::new();
        }
        let running: std::collections::HashSet<_> = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| Some(&self.agent_account(card.id)?.id))
            .collect();
        low.retain(|(_, account)| running.contains(&account.id) || self.starts_chats_on(account));
        low.sort_by(|(one, _), (other, _)| one.0.cmp(&other.0).then(one.1.total_cmp(&other.1)));
        let mut accounts: Vec<&AccountState> = Vec::with_capacity(low.len());
        for (_, account) in low {
            if !accounts.iter().any(|known| same_login(known, account)) {
                accounts.push(account);
            }
        }
        accounts
    }

    /// Whether the reader's next chat could start on `account`: it is where
    /// an agent they have open, or the one new chats start with, starts.
    fn starts_chats_on(&self, account: &AccountState) -> bool {
        let provider = account.account.provider;
        (self.chat_open_on(provider) || self.default_chat_provider() == Some(provider))
            && self.default_account(provider).id() == account.id
    }

    fn bar_accounts(&self) -> BarAccounts<'_> {
        let current = self
            .agent_in_front()
            .and_then(|card| self.agent_account(card));
        let mut low = self.low_accounts_in_use();
        if let Some(current) = current {
            low.retain(|account| account.id != current.id && !same_login(account, current));
        }
        let now = self.account_ui.now_ms;
        let current = current.filter(|account| {
            self.figures_chosen(account.account.provider)
                || (self.account_warns(account, now)
                    && !self.not_said_out(vec![*account]).is_empty())
        });
        BarAccounts {
            current,
            low: self.not_said_out(low),
        }
    }

    /// Whether the reader chose figures of `provider`'s accounts for the bar.
    fn figures_chosen(&self, provider: Provider) -> bool {
        self.settings
            .usage_preview_rows
            .get(provider.executable())
            .is_some_and(|rows| !rows.is_empty())
    }

    /// `account` by its leading limit (the week of its main models).
    fn lead_chip(&self, account: &AccountState, now: Millis) -> Chip {
        chip(
            account,
            account.name(),
            now,
            self.settings.account_usage_display,
        )
    }

    /// `account` as the bar draws it. Without a choice of its own: the week,
    /// plus the shorter limit only while it warns. With a choice: what was
    /// chosen, plus any warning.
    fn segment(&self, account: &AccountState, chosen: bool, now: Millis) -> Segment {
        let mode = self.settings.account_usage_display;
        let provider = account.account.provider;
        let lead = self.lead_chip(account, now);
        let lead_window = account.headline(now);
        let shorter = shorter_summary(account, now, mode).filter(|shorter| shorter.warns);
        let out = account
            .usage()
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| is_out(snapshot, lead_window, now));
        let selected = (chosen && !out)
            .then(|| self.settings.usage_preview_rows.get(provider.executable()))
            .flatten();
        let mut figures = if selected.is_some() {
            let mut figures = preview_chips(account, account.name(), now, selected, mode);
            let lead_selected = lead_window.is_some_and(|window| {
                preview_row_included(selected, &preview_window_key(provider, window))
            });
            if lead.tone.warns() && !lead_selected {
                figures.insert(0, choice_chip(account, now, mode));
            }
            figures
        } else {
            vec![lead]
        };
        if let Some(shorter) = shorter
            && !preview_row_included(selected, &shorter.preview_key)
        {
            figures.push(Chip {
                text: shorter.text,
                when: None,
                usage_fraction: None,
                tone: shorter.tone,
                known: true,
                tooltip: RichTip::new(account.name().to_owned()),
            });
        }
        figures.retain(|figure| figure.known);
        let (agent, name) = self.bar_name(account);
        Segment {
            provider,
            agent,
            name,
            figures,
        }
    }

    /// What the bar calls `account`, with its agent's name where its own
    /// does not begin with it. The one login of an agent that says nothing
    /// of who it is goes by the agent alone.
    fn bar_name(&self, account: &AccountState) -> (Option<&'static str>, String) {
        let state = &self.account_ui;
        let agent = account.name();
        let alone = state
            .of(account.account.provider)
            .filter(|other| state.shown_in_switcher(other))
            .take(2)
            .count()
            < 2;
        if alone
            && account.account.is_system()
            && account.email(&state.registry).is_none()
            && state.registry.label(&account.account).is_none()
        {
            return (None, agent.to_owned());
        }
        let name = state.short_name(account);
        let says_agent = name.starts_with(agent);
        ((!says_agent).then_some(agent), name)
    }

    /// The accounts at the bar's leading end, as the one control that opens
    /// their popup. It takes no room where no agent has an account.
    fn status_bar_accounts(&self) -> Element<'_, Message> {
        let mut listed = self.popup_accounts();
        let Some(first) = listed.next() else {
            return iced::widget::Space::new().into();
        };
        let sole = listed.next().is_none().then(|| first.id.clone());
        let now = self.account_ui.now_ms;
        let BarAccounts { current, low } = self.bar_accounts();
        let mut segments: Vec<Segment> = Vec::with_capacity(2);
        for (account, chosen) in current
            .map(|account| (account, true))
            .into_iter()
            .chain(low.first().map(|account| (*account, false)))
        {
            let mut segment = self.segment(account, chosen, now);
            // The composer above says which account the agent in front runs
            // on, so the agent's name does here. Any other account's address
            // is what tells it from that one.
            if chosen && self.only_one_named_in_view(account) {
                segment.agent = None;
                account.name().clone_into(&mut segment.name);
            }
            segments.push(segment);
        }
        let more = low.len().saturating_sub(1);
        let mut candidates: Vec<Element<'_, Message>> = Vec::with_capacity(DETAILS.len());
        let mut tip;
        let words;
        if segments.is_empty() {
            words = None;
            candidates.push(
                one_line("Accounts")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
            tip = RichTip::new("Show every account and what it has left");
        } else {
            for detail in DETAILS {
                let mut items: Vec<Element<'_, Message>> = Vec::new();
                for segment in &segments {
                    if !items.is_empty() {
                        items.push(
                            widget::container(design::vertical_rule())
                                .height(RULE_HEIGHT)
                                .into(),
                        );
                    }
                    items.push(segment.view(detail));
                }
                if more > 0 {
                    items.push(
                        one_line(format!("+{more} more"))
                            .class(ChipTone::Low.alert_class())
                            .into(),
                    );
                }
                candidates.push(
                    widget::row::with_children(items)
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                );
            }
            words = Some(
                segments
                    .iter()
                    .map(Segment::words)
                    .chain((more > 0).then(|| format!("{more} more running low")))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            tip = match current {
                Some(account) => self.account_tip(account, now),
                None => RichTip::new("Running low"),
            };
            tip = tip.rows(low.iter().map(|account| {
                let chip = self.lead_chip(account, now);
                let shorter = shorter_summary(account, now, self.settings.account_usage_display)
                    .filter(|shorter| shorter.warns);
                let detail = match (chip.when, shorter) {
                    (Some(when), Some(shorter)) => Some(format!("{when} · {}", shorter.text)),
                    (None, Some(shorter)) => Some(shorter.text),
                    (when, None) => when,
                };
                TipRow::new(self.agent_and_name(account), chip.text)
                    .detail_maybe(detail)
                    .warning()
            }));
        }
        let open = self.accounts_popup_is_open() && !self.modal_is_open();
        let press = match sole {
            _ if open => Action::Dismiss(widget::Id::new(BAR_CONTROL_ID)),
            // A list of one is that one's details.
            Some(id) => Action::Popover(Some(id)),
            None => Action::AccountList,
        };
        let button = widget::button::custom(crate::ui_controls::trailing(
            crate::ui_controls::first_fit(candidates),
            widget::icon(Icon::ChevronUp.handle()).size(CHIP_ICON_SIZE),
            space::XS,
        ))
        .name(match words {
            Some(words) => format!("Accounts: {words}"),
            None => "Accounts".to_owned(),
        })
        .description(tip.plain())
        .id(widget::Id::new(BAR_CONTROL_ID))
        .selected(open)
        .class(crate::ui_controls::control_style(open, None))
        .height(CHIP_HEIGHT)
        .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
        .on_press(Message::AccountUi(press));
        self.chrome_popover(
            chrome_ui::Popup::Accounts,
            crate::interaction::tooltip(button, tip),
            open,
        )
    }

    fn agent_and_name(&self, account: &AccountState) -> String {
        match self.bar_name(account) {
            (Some(agent), name) => format!("{agent} · {name}"),
            (None, name) => name,
        }
    }

    /// Everything an account's figures say: each limit it reports by name,
    /// with what is left of it and when it resets.
    fn account_tip(&self, account: &AccountState, now: Millis) -> RichTip<'static> {
        let title = self.agent_and_name(account);
        match account_gauge(account, now, self.settings.account_usage_display) {
            Some(gauge) => gauge.detail(RichTip::new(title)),
            None => chip(account, &title, now, self.settings.account_usage_display).tooltip,
        }
    }

    /// The accounts popup: every account, or the details of the one opened.
    pub(in crate::app) fn account_popover_content(&self) -> Element<'_, Message> {
        let sections = match self.account_popover() {
            Some(account) => self.account_popover_details(account),
            None => self.account_popover_list(),
        };
        self.account_popover_body(sections)
    }

    pub(super) fn account_popover_body<'a>(
        &self,
        sections: Vec<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        // Reserve the status bar and a small separation from the window edge.
        // The complete surface scrolls, so warnings and every account remain
        // reachable even when their labels span several lines.
        let height = (self.window_geometry.height - CHIP_HEIGHT - 2.0 * space::XS).max(0.0);
        // The list and an account's details each keep their own place.
        let page = if self.account_popover().is_some() {
            "account-popover-details"
        } else {
            "account-popover-list"
        };
        widget::container(crate::ui_controls::popover_scroll(
            widget::column::with_children(sections).spacing(space::S),
            widget::Id::new(page),
            height,
            crate::ui_controls::SCROLLING_FRAME,
        ))
        .width(account_popover_width())
        .into()
    }

    pub(super) fn account_popover_details<'a>(
        &'a self,
        account: &'a AccountState,
    ) -> Vec<Element<'a, Message>> {
        let now = self.account_ui.now_ms;
        let mut sections: Vec<Element<'a, Message>> = Vec::new();
        if self.popup_accounts().take(2).count() > 1 {
            sections.push(
                crate::ui_controls::list_row(Some(Icon::ChevronLeft), "All accounts")
                    .dense()
                    .menu()
                    .on_press(Message::AccountUi(Action::AccountList))
                    .into(),
            );
            sections.push(design::horizontal_rule());
        }
        let mut details = vec![self.account_details(account, now, Placement::Popover)];
        details.extend(self.new_chats_choice(account));
        // They start where the list's rows start their content, inside the
        // rows' highlight.
        sections.push(
            widget::container(
                widget::column::with_children(details)
                    .spacing(space::S)
                    .width(Length::Fill),
            )
            .padding([0.0, design::list::INSET])
            .into(),
        );
        sections
    }

    /// Whether new chats of the account's agent start on it, and the way to
    /// have them do so. Nothing where there is no choice to make: one
    /// account, one its agent picks between itself, or a disputed login.
    fn new_chats_choice<'a>(&self, account: &AccountState) -> Option<Element<'a, Message>> {
        let provider = account.account.provider;
        let starts = self.starts_new_work(provider)?;
        if account.account.is_brokered() || self.account_ui.login_conflict(account).is_some() {
            return None;
        }
        let state = &self.account_ui;
        let mut rows: Vec<Element<'a, Message>> = Vec::new();
        let why: Option<String> = match &starts.default {
            None => {
                let mut line =
                    "Automatic: cagents picks the account for each new chat by what every account has left."
                        .to_owned();
                if let Some(next) = self
                    .most_to_spare(provider)
                    .filter(|next| next.account == account.id)
                {
                    line.push(' ');
                    line.push_str("Most to spare right now: ");
                    line.push_str(&next.caption(state.forecasts.accounts.get(&account.id)));
                    line.push('.');
                }
                Some(line)
            }
            Some(default) if default == &account.id => {
                if starts.account == account.id {
                    Some(format!(
                        "Default for new {} chats. While it is out, they start on another.",
                        account.name()
                    ))
                } else {
                    let reason = if starts.default_signed_out {
                        "signed out"
                    } else {
                        "out"
                    };
                    let fallback = state
                        .account(&starts.account)
                        .map(|other| state.short_name(other))
                        .unwrap_or_else(|| "another account".to_owned());
                    Some(format!(
                        "Default for new {} chats, currently {reason}. New chats start on {fallback} until it is ready.",
                        account.name()
                    ))
                }
            }
            Some(default) if starts.account == account.id => {
                let reason = if starts.default_signed_out {
                    "signed out"
                } else {
                    "out"
                };
                let default_name = state
                    .account(default)
                    .map(|other| state.short_name(other))
                    .unwrap_or_else(|| "your default account".to_owned());
                Some(format!(
                    "New {} chats start here while {default_name} is {reason}.",
                    account.name()
                ))
            }
            Some(_) => None,
        };
        if let Some(why) = why {
            rows.push(
                design::caption(why)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        if starts.default.as_ref() != Some(&account.id) {
            rows.push(
                crate::ui_controls::button::secondary(format!(
                    "Use for new {} chats",
                    account.name()
                ))
                .on_press(Message::AccountUi(Action::SetDefault(account.id.clone())))
                .into(),
            );
        }
        Some(
            widget::column::with_children(rows)
                .spacing(space::XS)
                .into(),
        )
    }

    /// Every account: those in use that are nearly out first, then the rest
    /// under their agents.
    pub(super) fn account_popover_list(&self) -> Vec<Element<'_, Message>> {
        let current = self
            .agent_in_front()
            .and_then(|card| self.agent_account(card))
            .map(|account| &account.id);
        let low = self.low_accounts_in_use();
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::container(
                widget::row::with_children(vec![
                    widget::container(design::heading("Accounts"))
                        .width(Length::Fill)
                        .into(),
                    crate::ui_controls::button::quiet("Manage")
                        .compact()
                        .name("Manage accounts")
                        .on_press(Message::AccountUi(Action::OpenPane))
                        .into(),
                ])
                .align_y(Alignment::Center),
            )
            .padding(Padding {
                left: design::list::INSET,
                ..Padding::ZERO
            })
            .into(),
        ];
        if !low.is_empty() {
            let signed_out = low.iter().any(|account| {
                account
                    .usage()
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin)
            });
            rows.push(list_heading(
                None,
                if signed_out {
                    "Running low or signed out"
                } else {
                    "Running low"
                },
                None,
            ));
            rows.extend(
                low.iter()
                    .copied()
                    .map(|account| self.account_row(account, true, current)),
            );
        }
        for provider in Account::REPORTED {
            let mut rest = self
                .popup_accounts()
                .filter(|account| account.account.provider == provider)
                .filter(|account| !low.iter().any(|known| known.id == account.id))
                .peekable();
            if rest.peek().is_none() {
                continue;
            }
            let automatic = self
                .starts_new_work(provider)
                .is_some_and(|starts| starts.default.is_none())
                .then_some((
                    "Automatic",
                    "cagents picks the account for each new chat by what every account has left.",
                ));
            rows.push(list_heading(Some(provider), provider.label(), automatic));
            rows.extend(rest.map(|account| self.account_row(account, false, current)));
        }
        vec![crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(Length::Fill),
        )]
    }

    /// One account of the popup's list, which opens its details.
    /// `names_agent` says which agent's it is, where no heading does.
    fn account_row<'a>(
        &'a self,
        account: &'a AccountState,
        names_agent: bool,
        current: Option<&AccountId>,
    ) -> Element<'a, Message> {
        let state = &self.account_ui;
        let now = state.now_ms;
        let mode = self.settings.account_usage_display;
        let provider = account.account.provider;
        let (window, summary) = choice_figure(account, now, mode);
        let conflict = state.login_conflict(account);
        let shorter = (conflict.is_none() && account.usage().present)
            .then(|| shorter_summary(account, now, mode))
            .flatten();
        let ring: Element<'a, Message> = match summary
            .usage_fraction
            .filter(|_| conflict.is_none() && account.usage().present)
        {
            Some(fraction) => {
                crate::ui_controls::budget_radial_toned(fraction, summary.tone.ring_tone())
            }
            None => iced::widget::Space::new().into(),
        };
        let (window, figure, tone) = match &conflict {
            Some(conflict) => (None, conflict.label().to_owned(), ChipTone::Attention),
            // Figures for a home that has gone are stale.
            None if !account.usage().present => (None, "Unavailable".to_owned(), ChipTone::Stale),
            None => (window, summary.words().into_owned(), summary.tone),
        };
        let name = state.short_name(account);
        let mut spoken = vec![
            name.clone(),
            match window {
                Some(window) => format!("{window}: {figure}"),
                None => figure.clone(),
            },
        ];
        if let Some(shorter) = &shorter {
            spoken.push(shorter.text.clone());
        }
        let mut line: Vec<Element<'a, Message>> = Vec::new();
        if names_agent && !name.starts_with(provider.label()) {
            spoken.insert(0, provider.label().to_owned());
            line.push(
                design::body(provider.label())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        // A long login gives way in the middle, keeping the domain that
        // often tells two addresses apart.
        line.push(
            crate::ui_controls::fade_text(name.clone())
                .edge(crate::ui_controls::FadeEdge::Middle)
                .width(Length::Fill)
                .into(),
        );
        let mut tags: Vec<Element<'a, Message>> = Vec::new();
        if current == Some(&account.id) {
            spoken.push("this chat".to_owned());
            tags.push(one_line("This chat").into());
        }
        // In the list, say the one thing that matters: which single account
        // new chats will start on when a default is set (whether the default
        // itself or the fallback while it is out). Automatic mode is shown on
        // the provider heading, and default/origin details live in the account
        // details view.
        if let Some(starts) = self.starts_new_work(provider)
            && starts.default.is_some()
            && starts.account == account.id
        {
            let why = starts
                .tag(&account.id)
                .map(|(_, why)| why)
                .unwrap_or("New chats start on this account.");
            spoken.push("New chats".to_owned());
            tags.push(crate::interaction::tooltip(one_line("New chats"), why));
        }
        let caption =
            |text: String| crate::ui_controls::FadeText::caption(text).class(tone.alert_class());
        let lead_caption: Element<'a, Message> = match (window, &shorter) {
            (Some(window), Some(_)) => caption(format!("{window}: {figure}")).into(),
            // A limit's long name gives way before what is left of it and
            // when it resets.
            (Some(window), None) => crate::ui_controls::split_line(
                caption(format!("{window}:")),
                caption(format!(" {figure}")),
            )
            .whole_qualifier()
            .into(),
            (None, Some(_)) => caption(figure).into(),
            (None, None) => caption(figure).width(Length::Fill).into(),
        };
        let under: Vec<Element<'a, Message>> = vec![match shorter {
            Some(shorter) => {
                let secondary = widget::container(
                    crate::ui_controls::FadeText::caption(shorter.text)
                        .class(shorter.tone.alert_class()),
                )
                .padding(Padding {
                    left: space::M,
                    ..Padding::ZERO
                });
                let split = crate::ui_controls::split_line(lead_caption, secondary);
                if shorter.warns {
                    split.whole_qualifier().into()
                } else {
                    split.into()
                }
            }
            None => lead_caption,
        }];
        if !tags.is_empty() {
            let mut separated: Vec<Element<'a, Message>> = Vec::with_capacity(tags.len() * 2 - 1);
            for (index, tag) in tags.into_iter().enumerate() {
                if index > 0 {
                    separated.push(
                        one_line("·")
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    );
                }
                separated.push(tag);
            }
            line.push(
                widget::row::with_children(separated)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into(),
            );
        }
        let columns = |items: Vec<Element<'a, Message>>| {
            widget::row::with_children(items)
                .spacing(space::S)
                .align_y(Alignment::Center)
        };
        let tip = self.account_tip(account, now);
        crate::interaction::tooltip(
            crate::ui_controls::list_row(None, name)
                .icon_element(ring)
                .label(columns(line))
                .caption_element(columns(under))
                .menu()
                .name(spoken.join(", "))
                .description(tip.plain())
                .on_press(Message::AccountUi(Action::Popover(Some(
                    account.id.clone(),
                )))),
            tip,
        )
    }
}

/// The agent a saved pane runs, and how it was launched.
fn saved_launch(kind: &CardKind) -> Option<(Provider, &LaunchRecipe)> {
    match kind {
        CardKind::Chat(session) => Some((session.launch.provider, &session.launch.recipe)),
        CardKind::Terminal(session) => Some((
            Provider::recognize_launch(&session.launch)?,
            &session.launch,
        )),
        _ => None,
    }
}

/// Whether two of an agent's homes are signed in as the same person, whose
/// allowance they then share.
fn same_login(one: &AccountState, other: &AccountState) -> bool {
    one.account.provider == other.account.provider
        && one
            .usage()
            .identity
            .as_ref()
            .zip(other.usage().identity.as_ref())
            .is_some_and(|(one, other)| one.same_login(other))
}

/// Names the rows beneath it in the popup's list, with the agent's icon in
/// the rows' icon column and an optional trailing note (such as `Automatic`).
fn list_heading<'a>(
    provider: Option<Provider>,
    label: &'static str,
    note: Option<(&'static str, &'static str)>,
) -> Element<'a, Message> {
    let icon: Option<Element<'a, Message>> = provider.map(|provider| {
        widget::icon(crate::ui_controls::provider_icon(provider))
            .size(CHIP_ICON_SIZE)
            .into()
    });
    let mut items: Vec<Element<'a, Message>> = icon
        .into_iter()
        .chain([design::section_heading(label).width(Length::Fill).into()])
        .collect();
    if let Some((tag, tip)) = note {
        items.push(crate::interaction::tooltip(one_line(tag), tip));
    }
    widget::container(
        widget::row::with_children(items)
            .spacing(space::S)
            .align_y(Alignment::Center),
    )
    .padding(Padding {
        top: space::S,
        right: design::list::INSET,
        bottom: space::XXS,
        left: design::list::INSET,
    })
    .into()
}

#[cfg(test)]
mod tests;
