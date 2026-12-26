//! The bar along the bottom of the window, and its accounts popup.
//!
//! The bar shows one quiet preview (icon, weekly ring, and figure) for every
//! enabled agent that has an account with figures, in [`Account::REPORTED`]
//! order: the chat in front's account for its agent, and the account new chats
//! use for every other agent, unless the reader chose different rows or "Only
//! when low" for that agent. A low main week takes its warning color and says
//! when it resets; any other account in use whose main week is low (and which
//! no chat in view already says is out) is named after the previews, most
//! urgent first. Every account and every figure is in the popup.

use super::*;
use crate::app::chat_ui::limit_wait::SaidOut;

/// Between two accounts in the bar.
const RULE_HEIGHT: f32 = 12.0;
/// How many agent panes the bar remembers having been in front.
const RECENT_AGENTS: usize = 8;

/// The accounts the bar shows.
struct BarAccounts<'a> {
    /// One preview per enabled agent that has figures and is not set to "Only
    /// when low", in [`Account::REPORTED`] order.
    previews: Vec<&'a AccountState>,
    /// Accounts in use whose main week is low and which no preview speaks for
    /// (and no chat in view already says are out), the most urgent first.
    low: Vec<&'a AccountState>,
}

/// One account as the bar draws it.
struct Segment {
    provider: Provider,
    /// The account's name where the bar needs to tell it apart: the chat in
    /// front's account when its agent has several accounts and the composer
    /// doesn't already name it, or an extra low account not spoken for by a
    /// preview.
    name: Option<String>,
    /// What it has left (main week, or user-chosen rows, plus warning 5-hour).
    figures: Vec<Chip>,
    /// Whether this preview speaks for the chat in front.
    in_front: bool,
    /// Whether this account's main week warns (or it is an extra low account).
    low: bool,
}

/// How much of a segment's figures is drawn at a given bar width.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FigureDetail {
    /// Full figure text (plus reset time on warning figures when enabled).
    Full,
    /// Percentage without the trailing `" left"` or `" used"` word.
    Percent,
    /// Icon and ring only (text omitted whenever a ring represents the limit).
    RingOnly,
    /// Segment omitted altogether.
    Hidden,
}

/// How much of the bar's accounts is said, from fullest to shortest, never
/// cutting a word.
#[derive(Clone, Copy)]
struct Detail {
    /// Whether warning figures show when they reset. Healthy figures never
    /// show reset times in the bar; the tooltip and popup say those.
    resets: bool,
    /// Whether segments that carry a name draw it.
    names: bool,
    /// Detail level for healthy agents not in front.
    others: FigureDetail,
    /// Detail level for the chat in front's preview and any low account.
    priority: FigureDetail,
    /// Whether to show `"+N more"` after an extra low account.
    more: bool,
}

const DETAILS: [Detail; 9] = [
    Detail {
        resets: true,
        names: true,
        others: FigureDetail::Full,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: true,
        others: FigureDetail::Full,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Full,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Percent,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::RingOnly,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Hidden,
        priority: FigureDetail::Full,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Hidden,
        priority: FigureDetail::Percent,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Hidden,
        priority: FigureDetail::RingOnly,
        more: true,
    },
    Detail {
        resets: false,
        names: false,
        others: FigureDetail::Hidden,
        priority: FigureDetail::RingOnly,
        more: false,
    },
];

/// Quiet text for healthy/stale bar figures; warning/destructive ink when low
/// or spent.
fn bar_figure_class(tone: ChipTone) -> cosmic::theme::Text {
    match tone {
        ChipTone::Low | ChipTone::Attention => cosmic::theme::Text::Custom(design::warning_text),
        ChipTone::Exhausted => cosmic::theme::Text::Custom(design::destructive_text),
        ChipTone::Current | ChipTone::Stale => cosmic::theme::Text::Custom(design::muted_text),
    }
}

fn strip_display_word(text: &str) -> &str {
    for suffix in [" left", " used"] {
        if let Some(prefix) = text.strip_suffix(suffix)
            && prefix.ends_with('%')
        {
            return prefix;
        }
    }
    text
}

fn figure_words(figure: &Chip, resets: bool) -> String {
    if figure.tone.warns() && resets {
        figure.words().into_owned()
    } else if !resets
        && figure.usage_fraction.is_none()
        && let Some((head, _)) = figure.text.split_once(" · ")
    {
        head.to_owned()
    } else {
        figure.text.clone()
    }
}

struct VisibleFigure {
    ring: Option<(f32, Option<design::Tone>)>,
    text: Option<(String, ChipTone)>,
}

impl Segment {
    fn figure_detail(&self, detail: Detail) -> FigureDetail {
        if self.in_front || self.low {
            detail.priority
        } else {
            detail.others
        }
    }

    /// The whole segment as one line, for screen readers.
    fn words(&self) -> String {
        let agent = (!self
            .name
            .as_deref()
            .is_some_and(|name| name.starts_with(self.provider.label())))
        .then_some(self.provider.label());
        agent
            .into_iter()
            .map(Cow::from)
            .chain(self.name.as_deref().map(Cow::from))
            .chain(
                self.figures
                    .iter()
                    .map(|figure| Cow::from(figure_words(figure, true))),
            )
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The rings and text fragments drawn for this segment at `detail`, or
    /// `None` when `detail` hides this segment altogether.
    fn visible_parts(&self, detail: Detail) -> Option<Vec<VisibleFigure>> {
        let mode = self.figure_detail(detail);
        if mode == FigureDetail::Hidden {
            return None;
        }
        let has_ring = self
            .figures
            .iter()
            .any(|figure| figure.usage_fraction.is_some());
        let mut parts = Vec::with_capacity(self.figures.len());
        for figure in &self.figures {
            let ring = figure
                .usage_fraction
                .map(|fraction| (fraction, figure.tone.ring_tone()));
            let text = match mode {
                FigureDetail::Hidden => None,
                FigureDetail::RingOnly => (!has_ring).then(|| figure_words(figure, false)),
                FigureDetail::Percent => {
                    Some(strip_display_word(&figure_words(figure, false)).to_owned())
                }
                FigureDetail::Full => Some(figure_words(figure, detail.resets)),
            };
            parts.push(VisibleFigure {
                ring,
                text: text.map(|words| (words, figure.tone)),
            });
        }
        Some(parts)
    }

    fn view<'a>(&self, detail: Detail) -> Option<Element<'a, Message>> {
        let parts = self.visible_parts(detail)?;
        let mut items: Vec<Element<'a, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(self.provider))
                .size(CHIP_ICON_SIZE)
                .into(),
        ];
        if detail.names
            && let Some(name) = &self.name
        {
            items.push(
                one_line(name.clone())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        for part in parts {
            if let Some((fraction, tone)) = part.ring {
                items.push(crate::ui_controls::budget_radial_toned(fraction, tone));
            }
            if let Some((words, tone)) = part.text {
                items.push(one_line(words).class(bar_figure_class(tone)).into());
            }
        }
        Some(
            widget::row::with_children(items)
                .spacing(design::GRID_UNIT * 1.5)
                .align_y(Alignment::Center)
                .into(),
        )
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

    /// The account a provider's bar preview speaks for when no chat of that
    /// agent is in front: the one new chats use, falling back to the registry
    /// default or first listed account (as 0.2.19's `chip_lead` did).
    fn provider_lead(&self, provider: Provider, now: Millis) -> Option<&AccountState> {
        let state = &self.account_ui;
        if !state.uses(provider) {
            return None;
        }
        let present: Vec<&AccountState> = state
            .of(provider)
            .filter(|account| state.shown_in_switcher(account))
            .collect();
        let used = state.new_work_account(provider, now).id();
        present
            .iter()
            .find(|account| account.id == used)
            .or_else(|| {
                present
                    .iter()
                    .find(|account| state.registry.is_default(&account.account))
            })
            .or_else(|| present.first())
            .copied()
    }

    /// Whether `provider` always shows a bar preview (no entry means the week
    /// is always shown; an explicitly empty list means "Only when low").
    fn preview_enabled(&self, provider: Provider) -> bool {
        self.settings
            .usage_preview_rows
            .get(provider.executable())
            .is_none_or(|rows| !rows.is_empty())
    }

    fn provider_has_several_accounts(&self, provider: Provider) -> bool {
        let state = &self.account_ui;
        state
            .of(provider)
            .filter(|other| state.shown_in_switcher(other))
            .take(2)
            .count()
            > 1
    }

    /// Whether `account` has figures to show in an always-on bar preview.
    /// Signed-out accounts (`NeedsLogin`) are omitted here so an unused
    /// signed-out agent stays out of the bar; when in use,
    /// [`Self::low_accounts_in_use`] surfaces them after the previews.
    fn has_bar_figures(&self, account: &AccountState, now: Millis) -> bool {
        let Some(snapshot) = account.usage().snapshot.as_ref() else {
            return false;
        };
        if snapshot.status == UsageStatus::NeedsLogin {
            return false;
        }
        !self.segment_figures(account, true, now).is_empty()
    }

    fn bar_accounts(&self) -> BarAccounts<'_> {
        let now = self.account_ui.now_ms;
        let front = self
            .agent_in_front()
            .and_then(|card| self.agent_account(card));
        let mut previews: Vec<&AccountState> = Vec::new();
        for provider in Account::REPORTED {
            if !self.account_ui.uses(provider) || !self.preview_enabled(provider) {
                continue;
            }
            let account = match front {
                Some(account) if account.account.provider == provider => account,
                _ => match self.provider_lead(provider, now) {
                    Some(account) => account,
                    None => continue,
                },
            };
            if self.has_bar_figures(account, now) {
                previews.push(account);
            }
        }
        let mut low = self.low_accounts_in_use();
        low.retain(|account| {
            !previews
                .iter()
                .any(|shown| shown.id == account.id || same_login(shown, account))
        });
        BarAccounts {
            previews,
            low: self.not_said_out(low),
        }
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

    /// The figures drawn for `account` in the bar. Without an explicit row
    /// selection (or when a non-empty selection names no row this account
    /// reports): the main models' week, plus the 5-hour limit only while it
    /// warns. With a selection that matches this account: those rows, plus any
    /// weekly or 5-hour warning.
    fn segment_figures(&self, account: &AccountState, chosen: bool, now: Millis) -> Vec<Chip> {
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
            .flatten()
            .filter(|rows| rows.is_empty() || reports_any_preview_row(account, rows));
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
        figures
    }

    /// `account` as the bar draws it: a preview when `chosen` is true, or an
    /// extra low-in-use account named after the previews when `chosen` is
    /// false.
    fn segment(&self, account: &AccountState, chosen: bool, now: Millis) -> Segment {
        let provider = account.account.provider;
        let figures = self.segment_figures(account, chosen, now);
        let in_front = chosen
            && self
                .agent_in_front()
                .and_then(|card| self.agent_account(card))
                .is_some_and(|front| front.id == account.id);
        let low = !chosen || self.account_warns(account, now);
        let name = if chosen {
            (in_front
                && self.provider_has_several_accounts(provider)
                && !self.only_one_named_in_view(account))
            .then(|| self.account_ui.short_name(account))
        } else {
            Some(self.bar_name(account).1)
        };
        Segment {
            provider,
            name,
            figures,
            in_front,
            low,
        }
    }

    /// What the bar calls `account`, with its agent's name where its own
    /// does not begin with it. The one login of an agent that says nothing
    /// of who it is goes by the agent alone.
    fn bar_name(&self, account: &AccountState) -> (Option<&'static str>, String) {
        let state = &self.account_ui;
        let agent = account.name();
        let alone = !self.provider_has_several_accounts(account.account.provider);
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

    /// One row of the status bar's multi-account tooltip: agent, account,
    /// weekly figure, reset time, and 5-hour figure.
    fn bar_tip_row(&self, account: &AccountState, now: Millis) -> TipRow<'static> {
        let lead = self.lead_chip(account, now);
        let chip = if lead.known {
            lead
        } else {
            self.segment_figures(account, true, now)
                .into_iter()
                .next()
                .unwrap_or(lead)
        };
        let shorter = shorter_summary(account, now, self.settings.account_usage_display);
        let detail = match (chip.when, shorter) {
            (Some(when), Some(shorter)) => Some(format!("{when} · {}", shorter.text)),
            (None, Some(shorter)) => Some(shorter.text),
            (when, None) => when,
        };
        let row = TipRow::new(self.agent_and_name(account), chip.text).detail_maybe(detail);
        if chip.tone.warns() {
            row.warning()
        } else if chip.tone == ChipTone::Stale {
            row.secondary()
        } else {
            row
        }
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
        let BarAccounts { previews, low } = self.bar_accounts();
        let mut segments: Vec<Segment> =
            Vec::with_capacity(previews.len() + usize::from(!low.is_empty()));
        for account in &previews {
            segments.push(self.segment(account, true, now));
        }
        if let Some(account) = low.first() {
            segments.push(self.segment(account, false, now));
        }
        let more = low.len().saturating_sub(1);
        let mut candidates: Vec<Element<'_, Message>> = Vec::with_capacity(DETAILS.len());
        let tip;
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
                    let Some(view) = segment.view(detail) else {
                        continue;
                    };
                    if !items.is_empty() {
                        items.push(
                            widget::container(design::vertical_rule())
                                .height(RULE_HEIGHT)
                                .into(),
                        );
                    }
                    items.push(view);
                }
                if items.is_empty() {
                    candidates.push(
                        one_line("Accounts")
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    );
                    break;
                }
                if more > 0 && detail.more {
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
            tip = match (previews.as_slice(), low.as_slice()) {
                ([only], []) => self.account_tip(only, now),
                ([], _) => RichTip::new("Running low")
                    .rows(low.iter().map(|account| self.bar_tip_row(account, now))),
                _ => RichTip::new("Accounts").rows(
                    previews
                        .iter()
                        .chain(low.iter())
                        .map(|account| self.bar_tip_row(account, now)),
                ),
            };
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

/// Whether `account`'s latest snapshot reports at least one row in `selected`.
fn reports_any_preview_row(account: &AccountState, selected: &[String]) -> bool {
    let Some(snapshot) = account.usage().snapshot.as_ref() else {
        return false;
    };
    let provider = account.account.provider;
    selected.iter().any(|row| {
        (row == "credits" && snapshot.credits.is_some())
            || snapshot
                .windows
                .iter()
                .any(|window| preview_window_key(provider, window) == *row)
    })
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
