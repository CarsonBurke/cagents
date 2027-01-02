//! The bar along the bottom of the window, and its accounts popups.
//!
//! The bar leads with an accounts icon, then shows one quiet preview (icon,
//! weekly ring, and figure) for every enabled agent that has an account with
//! figures, in [`Account::REPORTED`] order: the chat in front's account for
//! its agent, as its composer names it, and for every other agent the account new chats start on, or
//! where cagents picks that, the one with the most to spare, unless the
//! reader chose different rows or "Only when low" for that agent. A low main
//! week says when it resets; any other account in use whose main week is low
//! (and which no chat in view already says is out) is named after the
//! previews, most urgent first. All of it stays in quiet ink: the bar takes
//! color only where the chat in front can't go on by itself, its account
//! taking no work and no other one stepping in.
//!
//! Each of them opens its own popup ([`PopupScope`]): the icon on every
//! account and every figure, a preview on its agent's accounts, and the
//! account running low on those running low.

use super::*;
use crate::app::chat_ui::limit_wait::SaidOut;

/// Between two accounts in the bar.
const RULE_HEIGHT: f32 = 12.0;
/// How many agent panes the bar remembers having been in front.
const RECENT_AGENTS: usize = 8;

/// The popup list's column of what each account has left, its ring and its
/// percent under `Weekly limit left`, and the one after it of when that
/// resets: `23h 59m` at its widest. Both at the default text size.
const AMOUNT_WIDTH: f32 = 96.0;
const RESETS_WIDTH: f32 = 56.0;

/// [`AMOUNT_WIDTH`] and [`RESETS_WIDTH`] at the reader's text size.
fn column_widths() -> (f32, f32) {
    let scale = design::text_body() / design::TEXT_BODY;
    ((AMOUNT_WIDTH * scale).ceil(), (RESETS_WIDTH * scale).ceil())
}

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
#[derive(Clone, PartialEq)]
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
    /// Whether the chat in front waits for the reader: this is its account,
    /// which takes no work, and nothing takes over from it.
    waits: bool,
    /// Whether this account's main week warns (or it is an extra low account).
    low: bool,
    /// How many more accounts run low than the one an extra low segment names.
    more: usize,
    /// The accounts its popup is about.
    scope: PopupScope,
    /// Whether its popup is open.
    open: bool,
    /// Everything its figures say.
    tip: RichTip<'static>,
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
        let mode = if self.in_front || self.low {
            detail.priority
        } else {
            detail.others
        };
        // The one whose popup is open stays to hold it.
        if self.open && mode == FigureDetail::Hidden {
            FigureDetail::RingOnly
        } else {
            mode
        }
    }

    /// The whole segment as one line, for screen readers.
    fn words(&self) -> String {
        let agent = (!self
            .name
            .as_deref()
            .is_some_and(|name| name.starts_with(self.provider.label())))
        .then_some(self.provider.label());
        let words = agent
            .into_iter()
            .map(Cow::from)
            .chain(self.name.as_deref().map(Cow::from))
            .chain(
                self.figures
                    .iter()
                    .map(|figure| Cow::from(figure_words(figure, true))),
            )
            .collect::<Vec<_>>()
            .join(" ");
        if self.more > 0 {
            format!("{words}, {} more running low", self.more)
        } else {
            words
        }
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

    /// The ink of a figure of `tone`: quiet, unless it is why the chat in
    /// front waits for the reader.
    fn ink(&self, tone: ChipTone) -> fn(&cosmic::Theme) -> cosmic::iced::widget::text::Style {
        if self.waits && tone.warns() {
            design::warning_text
        } else {
            design::muted_text
        }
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
                items.push(
                    one_line(words)
                        .class(cosmic::theme::Text::Custom(self.ink(tone)))
                        .into(),
                );
            }
        }
        if self.more > 0 && detail.more {
            items.push(
                one_line(format!("+{} more", self.more))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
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

#[cfg(test)]
thread_local! {
    /// How many times the pure retained status bar builder ran.
    static STATUS_BAR_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every input read by [`build_status_bar`] while no status-bar popup or
/// transient answer row is open. Passing this owned value to
/// [`cagents_ui_kit::retained_subtree::RetainedSubtree::pure`] skips
/// rebuilding the status bar and running its multi-pass [`crate::ui_controls::Shedding`]
/// layout on every unchanged frame.
#[derive(Clone, PartialEq)]
struct StatusBarProps {
    app_theme: settings::AppTheme,
    system_is_dark: bool,
    system_is_high_contrast: bool,
    #[cfg(target_os = "linux")]
    popup_surfaces: bool,
    trailing_edge_inset: u32,
    window_corners_sharp: bool,
    has_popup_accounts: bool,
    answer_takes_figures: bool,
    segments: Vec<Segment>,
    notice_attended: bool,
    phone_said: Option<String>,
    device_load: crate::app::device_load_ui::DeviceLoadStatusProps,
    phone_pairing: bool,
    phone_connected: usize,
    device_label: String,
    device_switching: Option<String>,
}

fn build_closed_segment_control(
    shed: &crate::ui_controls::Shedding,
    segment: &Segment,
) -> Element<'static, Message> {
    let content = crate::ui_controls::at_level(
        shed,
        DETAILS.iter().map(|detail| {
            segment
                .view(*detail)
                .unwrap_or_else(|| iced::widget::Space::new().into())
        }),
    );
    let opener = segment.scope.opener();
    let button = widget::button::custom(content)
        .name(segment.words())
        .description(segment.tip.plain())
        .id(opener)
        .selected(false)
        .class(crate::ui_controls::control_style(false, None))
        .height(CHIP_HEIGHT)
        .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
        .on_press(Message::AccountUi(Action::AccountList(segment.scope)));
    chrome_ui::closed_chrome_popover(
        chrome_ui::Popup::Accounts(segment.scope),
        crate::interaction::tooltip(button, segment.tip.clone()),
    )
}

fn build_status_bar(props: &StatusBarProps) -> Element<'static, Message> {
    #[cfg(test)]
    STATUS_BAR_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let accounts: Element<'static, Message> = if !props.has_popup_accounts {
        iced::widget::Space::new().into()
    } else {
        let icon = chrome_ui::closed_chrome_popover(
            chrome_ui::Popup::Accounts(PopupScope::All),
            crate::ui_controls::icon_button(Icon::Users, "Accounts")
                .compact()
                .id(PopupScope::All.opener())
                .selected(false)
                .on_press(Message::AccountUi(Action::AccountList(PopupScope::All))),
        );
        if props.answer_takes_figures || props.segments.is_empty() {
            icon
        } else {
            let shed = crate::ui_controls::Shedding::default();
            let shown: Vec<Vec<bool>> = props
                .segments
                .iter()
                .map(|segment| {
                    DETAILS
                        .iter()
                        .map(|detail| segment.figure_detail(*detail) != FigureDetail::Hidden)
                        .collect()
                })
                .collect();
            let mut items: Vec<Element<'static, Message>> =
                Vec::with_capacity(2 * props.segments.len());
            for (index, segment) in props.segments.iter().enumerate() {
                if index > 0 {
                    let ruled = (0..DETAILS.len())
                        .map(|level| {
                            shown[index][level] && shown[..index].iter().any(|before| before[level])
                        })
                        .collect();
                    items.push(crate::ui_controls::shown_at(
                        &shed,
                        ruled,
                        widget::container(design::vertical_rule())
                            .height(RULE_HEIGHT)
                            .padding([0.0, space::XXS]),
                    ));
                }
                items.push(crate::ui_controls::shown_at(
                    &shed,
                    shown[index].clone(),
                    build_closed_segment_control(&shed, segment),
                ));
            }
            widget::row::with_children(vec![
                icon,
                crate::ui_controls::shedding(
                    shed,
                    DETAILS.len(),
                    widget::row::with_children(items).align_y(Alignment::Center),
                ),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
        }
    };

    let notice_row: Element<'static, Message> = widget::row::with_children(vec![
        crate::interaction::attended(
            widget::Id::new("notices.row"),
            widget::container(iced::widget::Space::new().width(Length::Fill)).width(Length::Fill),
            None,
            props.notice_attended,
            |attended| Message::NoticeRow(crate::app::notice_row::Action::Attended(attended)),
        ),
        crate::interaction::said(widget::Id::new("phone.said"), props.phone_said.clone()),
    ])
    .into();

    let (phone_label, phone_tone) = if props.phone_pairing {
        (
            "Pairing a phone".to_owned(),
            Some(design::accent_color as fn(&cosmic::Theme) -> iced::Color),
        )
    } else if props.phone_connected > 0 {
        (
            if props.phone_connected == 1 {
                "Phone connected".to_owned()
            } else {
                format!("{} phones connected", props.phone_connected)
            },
            Some(design::success_color as fn(&cosmic::Theme) -> iced::Color),
        )
    } else {
        ("Phone".to_owned(), None)
    };
    let mut phone_control = crate::ui_controls::icon_button(Icon::Phone, phone_label)
        .compact()
        .id(widget::Id::new(crate::app::phone_ui::CONTROL_ID))
        .selected(false)
        .on_press(Message::Phone(crate::app::phone_ui::Action::Menu(true)));
    if let Some(tone) = phone_tone {
        phone_control = phone_control.tone(design::Tone::Themed(tone));
    }
    let phone_control = chrome_ui::closed_chrome_popover(chrome_ui::Popup::Phone, phone_control);

    let (device_leading, device_label): (Option<Element<'static, Message>>, String) =
        match &props.device_switching {
            Some(target) => (
                Some(crate::ui_controls::activity_spinner(
                    12.0,
                    design::accent_color,
                )),
                format!("Switching to {target}…"),
            ),
            None => (None, props.device_label.clone()),
        };
    let device_control = widget::button::custom(
        widget::row::with_children(
            device_leading
                .into_iter()
                .chain([
                    design::caption(device_label.clone())
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .into(),
                    widget::icon(Icon::ChevronUp.handle()).size(12).into(),
                ])
                .collect::<Vec<_>>(),
        )
        .spacing(space::XS)
        .align_y(Alignment::Center),
    )
    .name(format!("Device: {device_label}. Choose a device"))
    .id(widget::Id::new(crate::app::device_ui::MENU_CONTROL_ID))
    .selected(false)
    .class(crate::ui_controls::control_style(false, None))
    .height(20)
    .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
    .on_press(Message::Device(crate::app::device_ui::Action::Menu(true)));
    let device_control = chrome_ui::closed_chrome_popover(
        chrome_ui::Popup::Device,
        crate::interaction::tooltip(device_control, "Choose the device this window works on"),
    );

    let device_row: Element<'static, Message> = widget::row::with_children(vec![
        crate::app::device_load_ui::build_device_load_status(&props.device_load),
        phone_control,
        device_control,
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .into();

    let lead = widget::row::with_children(vec![accounts, notice_row])
        .spacing(space::S)
        .align_y(Alignment::Center);
    let bar = widget::container(crate::ui_controls::trailing(lead, device_row, space::S))
        .width(Length::Fill)
        .height(STATUS_BAR_HEIGHT - design::BORDER_WIDTH)
        .padding(Padding {
            right: space::S + f32::from_bits(props.trailing_edge_inset),
            ..Padding::from([0.0, space::S])
        })
        .align_y(Alignment::Center);
    let rounded = !props.window_corners_sharp;
    design::chrome_layer(
        widget::column::with_children(vec![design::chrome_horizontal_rule(), bar.into()])
            .width(Length::Fill),
        move |radius| iced::border::bottom(if rounded { radius } else { 0.0 }),
    )
    .into()
}

impl Cagents {
    /// The bar along the bottom of the window, or None while it is hidden.
    pub(in crate::app) fn status_bar(&self) -> Option<Element<'_, Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        let live_popover = matches!(
            self.chrome_ui.open_popup(),
            Some(
                chrome_ui::Popup::Accounts(_) | chrome_ui::Popup::Phone | chrome_ui::Popup::Device
            )
        );
        if live_popover || self.has_status_bar_answer() {
            return Some(
                cagents_ui_kit::retained_subtree::RetainedSubtree::<StatusBarProps, Message>::live(
                    self.status_bar_live(),
                )
                .with_size(iced::Size::new(Length::Fill, Length::Shrink))
                .into(),
            );
        }
        let props = self.status_bar_props();
        Some(
            cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_status_bar)
                .with_size(iced::Size::new(Length::Fill, Length::Shrink))
                .into(),
        )
    }

    fn status_bar_props(&self) -> StatusBarProps {
        let system = self.core.system_theme().cosmic();
        let has_popup_accounts = self.popup_accounts().next().is_some();
        let answer_takes_figures = has_popup_accounts && self.answer_takes_figures();
        let segments = if has_popup_accounts && !answer_takes_figures {
            self.bar_segments()
        } else {
            Vec::new()
        };
        let selected = crate::device::selected()
            .map(|device| device.name.as_str())
            .unwrap_or("local");
        let (phone_pairing, phone_connected) = self.phone_status_props();
        StatusBarProps {
            app_theme: self.settings.app_theme,
            system_is_dark: system.is_dark,
            system_is_high_contrast: system.is_high_contrast,
            #[cfg(target_os = "linux")]
            popup_surfaces: crate::app::chrome_popup::surfaces(),
            trailing_edge_inset: self.trailing_edge_inset().to_bits(),
            window_corners_sharp: self.window_corners_sharp(),
            has_popup_accounts,
            answer_takes_figures,
            segments,
            notice_attended: self.notice_row_attended(),
            phone_said: self.phone_said(),
            device_load: self.device_load_status_props(),
            phone_pairing,
            phone_connected,
            device_label: crate::app::device_ui::device_label(selected).to_owned(),
            device_switching: self.device_switching_label(),
        }
    }

    /// Live status bar builder used while a status-bar popover or transient
    /// answer row is open.
    fn status_bar_live(&self) -> Element<'_, Message> {
        let lead = widget::row::with_children(vec![self.status_bar_accounts(), self.notice_row()])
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
        let rounded = !self.window_corners_sharp();
        design::chrome_layer(
            widget::column::with_children(vec![design::chrome_horizontal_rule(), bar.into()])
                .width(Length::Fill),
            move |radius| iced::border::bottom(if rounded { radius } else { 0.0 }),
        )
        .into()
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

    /// Opens a bar popup on the account `card` runs on, or on all of them
    /// where that isn't known; dismissing it returns the keyboard to the
    /// pane. `None` while the bar is hidden.
    pub(in crate::app) fn show_account_of(&mut self, card: CardId) -> Option<Task<Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        let account = self.agent_account(card).map(|account| account.id.clone());
        let task = self.dispatch(Message::AccountUi(match account {
            Some(id) => Action::Popover(Some(id)),
            None => Action::AccountList(PopupScope::All),
        }));
        if let Some(scope) = self.accounts_popup_scope() {
            self.chrome_ui
                .note_opened_for(chrome_ui::Popup::Accounts(scope), card);
        }
        Some(task)
    }

    /// The accounts a bar popup on `scope` is about, each agent's together
    /// and by name.
    pub(super) fn scope_accounts(&self, scope: PopupScope) -> Vec<&AccountState> {
        let low = match scope {
            PopupScope::RunningLow => self.bar_accounts().low,
            _ => Vec::new(),
        };
        Account::REPORTED
            .into_iter()
            .filter(|provider| match scope {
                PopupScope::Provider(only) => only == *provider,
                _ => true,
            })
            .flat_map(|provider| {
                self.account_ui
                    .by_name(self.popup_accounts().filter(|account| {
                        account.account.provider == provider
                            && (scope != PopupScope::RunningLow
                                || low.iter().any(|known| known.id == account.id))
                    }))
            })
            .collect()
    }

    /// The bar control whose popup is about `account`: its agent's preview,
    /// else the account running low that the bar names, else the icon.
    pub(super) fn bar_scope_of(&self, account: &AccountState) -> PopupScope {
        if self.answer_takes_figures() {
            return PopupScope::All;
        }
        let provider = account.account.provider;
        let BarAccounts { previews, low } = self.bar_accounts();
        if previews
            .iter()
            .any(|shown| shown.account.provider == provider)
        {
            PopupScope::Provider(provider)
        } else if low.iter().any(|known| known.id == account.id) {
            PopupScope::RunningLow
        } else {
            PopupScope::All
        }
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
            && self.next_chat_account(provider, now_ms()) == account.id
    }

    /// The account the next chat of `provider` is likeliest to start on.
    /// The project's own choice comes first. Where cagents picks it, that is
    /// the one it would put first rather than the one the registry holds as
    /// the default, which only terminals start on then.
    fn next_chat_account(&self, provider: Provider, now: Millis) -> AccountId {
        if let Some(chosen) = self.pane_project_account(provider) {
            return chosen.id();
        }
        self.automatic_lead(provider)
            .cloned()
            .unwrap_or_else(|| self.account_ui.new_work_account(provider, now).id())
    }

    /// The account a provider's bar preview speaks for when no chat of that
    /// agent is in front: the one the next chat likely starts on, falling back to the registry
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
        let used = self.next_chat_account(provider, now);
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
        // The agent whose popup is open keeps its preview, which the popup
        // hangs from, even once it has nothing to show there.
        let held = match self.accounts_popup_scope() {
            Some(PopupScope::Provider(provider)) => Some(provider),
            _ => None,
        };
        let mut previews: Vec<&AccountState> = Vec::new();
        for provider in Account::REPORTED {
            let holds = held == Some(provider);
            if !self.account_ui.uses(provider) || !(holds || self.preview_enabled(provider)) {
                continue;
            }
            let account = match front {
                Some(account) if account.account.provider == provider => account,
                _ => match self.provider_lead(provider, now) {
                    Some(account) => account,
                    None => continue,
                },
            };
            if holds || self.has_bar_figures(account, now) {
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
        let scope = if chosen {
            PopupScope::Provider(provider)
        } else {
            PopupScope::RunningLow
        };
        Segment {
            provider,
            name,
            figures,
            in_front,
            waits: self.chat_in_front_waits_on(account),
            low,
            more: 0,
            scope,
            open: self.accounts_popup_scope() == Some(scope) && !self.modal_is_open(),
            tip: self.account_tip(account, now),
        }
    }

    /// Whether the chat in front runs on `account`, which takes no work now,
    /// and stays there until the reader does something about it.
    fn chat_in_front_waits_on(&self, account: &AccountState) -> bool {
        let state = &self.account_ui;
        state.routing_blocked(&account.account, state.now_ms)
            && self.agent_in_front().is_some_and(|card| {
                self.agent_account(card)
                    .is_some_and(|front| front.id == account.id)
                    && !self.another_account_takes_over(card)
            })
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
        if chip.tone == ChipTone::Stale {
            row.secondary()
        } else {
            row
        }
    }

    /// The accounts at the bar's leading end: the icon that opens the popup
    /// on every account, then each preview and the account running low, each
    /// opening its own. It takes no room where no agent has an account.
    fn status_bar_accounts(&self) -> Element<'_, Message> {
        if self.popup_accounts().next().is_none() {
            return iced::widget::Space::new().into();
        }
        let icon = self.accounts_icon();
        // In a narrow window the figures make way for an answer.
        if self.answer_takes_figures() {
            return icon;
        }
        let segments = self.bar_segments();
        if segments.is_empty() {
            return icon;
        }
        // Every control is in the tree once, however little it says.
        let shed = crate::ui_controls::Shedding::default();
        let shown: Vec<Vec<bool>> = segments
            .iter()
            .map(|segment| {
                DETAILS
                    .iter()
                    .map(|detail| segment.figure_detail(*detail) != FigureDetail::Hidden)
                    .collect()
            })
            .collect();
        let mut items: Vec<Element<'_, Message>> = Vec::with_capacity(2 * segments.len());
        for (index, segment) in segments.iter().enumerate() {
            if index > 0 {
                // Between it and the one shown before it.
                let ruled = (0..DETAILS.len())
                    .map(|level| {
                        shown[index][level] && shown[..index].iter().any(|before| before[level])
                    })
                    .collect();
                items.push(crate::ui_controls::shown_at(
                    &shed,
                    ruled,
                    widget::container(design::vertical_rule())
                        .height(RULE_HEIGHT)
                        .padding([0.0, space::XXS]),
                ));
            }
            items.push(crate::ui_controls::shown_at(
                &shed,
                shown[index].clone(),
                self.segment_control(&shed, segment),
            ));
        }
        widget::row::with_children(vec![
            icon,
            crate::ui_controls::shedding(
                shed,
                DETAILS.len(),
                widget::row::with_children(items).align_y(Alignment::Center),
            ),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    }

    /// The bar's segments: one per preview, then the first account running
    /// low that no preview speaks for, counting the rest.
    fn bar_segments(&self) -> Vec<Segment> {
        let now = self.account_ui.now_ms;
        let BarAccounts { previews, low } = self.bar_accounts();
        let mut segments: Vec<Segment> =
            Vec::with_capacity(previews.len() + usize::from(!low.is_empty()));
        for account in &previews {
            segments.push(self.segment(account, true, now));
        }
        if let Some(account) = low.first() {
            let mut segment = self.segment(account, false, now);
            segment.more = low.len() - 1;
            if segment.more > 0 {
                segment.tip = RichTip::new("Running low")
                    .rows(low.iter().map(|account| self.bar_tip_row(account, now)));
            }
            segments.push(segment);
        }
        segments
    }

    /// `segment` as the control that opens its popup, saying as much as the
    /// level `shed` is laid out at leaves room for.
    fn segment_control<'a>(
        &'a self,
        shed: &crate::ui_controls::Shedding,
        segment: &Segment,
    ) -> Element<'a, Message> {
        let content = crate::ui_controls::at_level(
            shed,
            DETAILS.iter().map(|detail| {
                segment
                    .view(*detail)
                    .unwrap_or_else(|| iced::widget::Space::new().into())
            }),
        );
        let opener = segment.scope.opener();
        let press = if segment.open {
            Action::Dismiss(opener.clone())
        } else {
            Action::AccountList(segment.scope)
        };
        let button = widget::button::custom(content)
            .name(segment.words())
            .description(segment.tip.plain())
            .id(opener)
            .selected(segment.open)
            .class(crate::ui_controls::control_style(segment.open, None))
            .height(CHIP_HEIGHT)
            .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
            .on_press(Message::AccountUi(press));
        self.chrome_popover(
            chrome_ui::Popup::Accounts(segment.scope),
            crate::interaction::tooltip(button, segment.tip.clone()),
            segment.open,
        )
    }

    /// The icon at the bar's leading end, which opens the popup on every
    /// account.
    fn accounts_icon(&self) -> Element<'_, Message> {
        let open = self.accounts_popup_scope() == Some(PopupScope::All) && !self.modal_is_open();
        let press = if open {
            Action::Dismiss(PopupScope::All.opener())
        } else {
            Action::AccountList(PopupScope::All)
        };
        let control = crate::ui_controls::icon_button(Icon::Users, "Accounts")
            .compact()
            .id(PopupScope::All.opener())
            .selected(open)
            .on_press(Message::AccountUi(press));
        self.chrome_popover(chrome_ui::Popup::Accounts(PopupScope::All), control, open)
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

    /// The accounts popup: its scope's accounts, or the details of the one
    /// opened.
    pub(in crate::app) fn account_popover_content(&self) -> Element<'_, Message> {
        let sections = match self.account_popover() {
            Some(account) => self.account_popover_details(account),
            None => {
                self.account_popover_list(self.accounts_popup_scope().unwrap_or(PopupScope::All))
            }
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
        let scope = self.accounts_popup_scope().unwrap_or(PopupScope::All);
        let listed = self.scope_accounts(scope);
        if listed.len() > 1 {
            let back = match scope {
                PopupScope::All => Cow::Borrowed("All accounts"),
                PopupScope::Provider(provider) => {
                    Cow::Owned(format!("All {} accounts", provider.label()))
                }
                PopupScope::RunningLow => Cow::Borrowed(running_low_heading(&listed)),
            };
            sections.push(
                crate::ui_controls::list_row(Some(Icon::ChevronLeft), back)
                    .dense()
                    .menu()
                    .on_press(Message::AccountUi(Action::AccountList(scope)))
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
                    "Auto: cagents picks the account for each new chat by what every account has left."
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
                        "New {} chats start on this account. While it is out, they start on another.",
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
                        "You chose this account for new {} chats. It is {reason}, so they start on {fallback} until it is ready.",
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
                    .unwrap_or_else(|| "the account you chose".to_owned());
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

    /// The accounts of `scope`: every account under its agent, one agent's,
    /// or those running low, each saying whose it is; and beneath each
    /// agent's, where its new chats start.
    pub(super) fn account_popover_list(&self, scope: PopupScope) -> Vec<Element<'_, Message>> {
        let accounts = self.scope_accounts(scope);
        let mut rows: Vec<Element<'_, Message>> = vec![match scope {
            PopupScope::All => popover_heading(None, "Accounts"),
            PopupScope::Provider(provider) => popover_heading(Some(provider), provider.label()),
            PopupScope::RunningLow => popover_heading(None, running_low_heading(&accounts)),
        }];
        let weekly = self.lists_weeks(&accounts);
        if accounts.iter().any(|account| {
            let stopped = self.account_ui.stopped(account, self.account_ui.now_ms);
            self.ring_fraction(account, stopped.as_ref()).is_some()
        }) {
            rows.push(column_headings(self.settings.account_usage_display, weekly));
        }
        let mut footer = None;
        match scope {
            PopupScope::All => {
                for provider in Account::REPORTED {
                    let mut own = accounts
                        .iter()
                        .copied()
                        .filter(|account| account.account.provider == provider)
                        .peekable();
                    if own.peek().is_none() {
                        continue;
                    }
                    rows.push(list_heading(provider));
                    rows.extend(own.map(|account| self.account_row(account, false, weekly)));
                    rows.extend(self.new_chats_line(provider));
                }
            }
            PopupScope::Provider(provider) => {
                rows.extend(
                    accounts
                        .into_iter()
                        .map(|account| self.account_row(account, false, weekly)),
                );
                footer = self.new_chats_line(provider);
            }
            PopupScope::RunningLow => rows.extend(
                accounts
                    .into_iter()
                    .map(|account| self.account_row(account, true, weekly)),
            ),
        }
        let mut sections = vec![crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(Length::Fill),
        )];
        if let Some(footer) = footer {
            sections.extend([design::horizontal_rule(), footer]);
        }
        sections
    }

    /// Whether every figure the list shows of `accounts` is of a week, which its
    /// heading then says for them all.
    fn lists_weeks(&self, accounts: &[&AccountState]) -> bool {
        let now = self.account_ui.now_ms;
        accounts
            .iter()
            .filter(|account| {
                let stopped = self.account_ui.stopped(account, now);
                self.ring_fraction(account, stopped.as_ref()).is_some()
            })
            .all(|account| {
                // One that refilled since it was read has only limits that are over.
                let refilled = || {
                    let windows = &account.usage().snapshot.as_ref()?.windows;
                    windows.iter().max_by_key(|window| window.span_secs)
                };
                account
                    .headline(now)
                    .or_else(refilled)
                    .is_none_or(|window| account::summary_label(window) == "Weekly")
            })
    }

    /// Where new chats of `provider` start, and the choice of it: cagents'
    /// pick for each, or one account. None where there is nothing to choose
    /// between.
    fn new_chats_line(&self, provider: Provider) -> Option<Element<'_, Message>> {
        let state = &self.account_ui;
        let starts = state.starts_new_work(provider, now_ms())?;
        let accounts = state.by_name(state.of(provider).filter(|account| {
            starts.default.as_ref() == Some(&account.id)
                || (state.shown_in_switcher(account)
                    && !account.account.is_brokered()
                    && state.login_conflict(account).is_none())
        }));
        let (options, choices): (Vec<String>, Vec<Action>) =
            std::iter::once(("Auto".to_owned(), Action::SetAutomatic(provider)))
                .chain(accounts.iter().map(|account| {
                    (
                        state.short_name(account),
                        Action::SetDefault(account.id.clone()),
                    )
                }))
                .unzip();
        let selected = match &starts.default {
            None => Some(0),
            Some(default) => accounts
                .iter()
                .position(|account| account.id == *default)
                .map(|index| index + 1),
        };
        let label = "New chats start on";
        let choice = crate::ui_controls::field::select(options, selected, move |index| {
            Message::AccountUi(choices[index].clone())
        })
        .quiet()
        .in_list()
        .id(new_chats_id(provider))
        .name(format!("{label}, {}", provider.label()));
        // Always wrapped, so choosing keeps the keyboard on the control.
        let choice = crate::interaction::tooltip(
            choice,
            if starts.default.is_none() {
                "cagents picks the account for each new chat by what every account has left."
            } else {
                "While this account is out, new chats start on another."
            },
        );
        let mut lines: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                design::body(label)
                    .class(cosmic::theme::Text::Custom(design::secondary_text))
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into(),
                iced::widget::Space::new().width(Length::Fill).into(),
                choice,
            ])
            .align_y(Alignment::Center)
            .into(),
        ];
        // The chosen account is still the choice while another stands in.
        if let Some(default) = starts
            .default
            .as_ref()
            .filter(|default| **default != starts.account)
            && let (Some(default), Some(instead)) =
                (state.account(default), state.account(&starts.account))
        {
            lines.push(
                design::caption(format!(
                    "{} is {}, so they start on {} for now.",
                    state.short_name(default),
                    if starts.default_signed_out {
                        "signed out"
                    } else {
                        "out"
                    },
                    state.short_name(instead),
                ))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            );
        }
        // A project's own choice comes before this one.
        if let Some(own) = self
            .pane_project_account(provider)
            .and_then(|own| state.account(&own.id()))
        {
            lines.push(
                design::caption(format!(
                    "New chats in this project start on {}.",
                    state.short_name(own)
                ))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            );
        }
        // The control's own padding ends the line where the rows end theirs.
        Some(
            widget::container(widget::column::with_children(lines).width(Length::Fill))
                .padding(Padding {
                    left: design::list::INSET,
                    ..Padding::ZERO
                })
                .into(),
        )
    }

    /// How much of its ring `account` fills, where anything is read of it.
    /// Out of usage, it has none left, whichever of its limits ran out.
    fn ring_fraction(&self, account: &AccountState, stopped: Option<&Stopped>) -> Option<f32> {
        let state = &self.account_ui;
        let mode = self.settings.account_usage_display;
        match stopped {
            Some(stopped) => stopped.out.then(|| usage_figure(1.0, mode).fraction),
            None => choice_figure(account, state.now_ms, mode)
                .1
                .usage_fraction
                .filter(|_| reads(state, account)),
        }
    }

    /// One account of the popup's list, which opens its details: its name,
    /// what is left beside its ring, and when that resets, each in a column
    /// of its own down the list. One that is stopped says why in place of a
    /// figure. `names_agent` says which agent's it is, where no heading does, and
    /// `weekly` that the heading says which limit the figures are of.
    fn account_row<'a>(
        &'a self,
        account: &'a AccountState,
        names_agent: bool,
        weekly: bool,
    ) -> Element<'a, Message> {
        let state = &self.account_ui;
        let now = state.now_ms;
        let mode = self.settings.account_usage_display;
        let provider = account.account.provider;
        let stopped = state.stopped(account, now);
        let (window, summary) = choice_figure(account, now, mode);
        let read = reads(state, account);
        let shorter = read.then(|| shorter_summary(account, now, mode)).flatten();
        let name = state.short_name(account);
        let mut spoken = vec![
            name.clone(),
            match window.filter(|_| read) {
                Some(window) => format!("{window}: {}", summary.words()),
                None if read => summary.words().into_owned(),
                None => stopped
                    .as_ref()
                    .map_or_else(String::new, |stopped| stopped.words.to_owned()),
            },
        ];
        if let Some(shorter) = &shorter {
            spoken.push(shorter.text.clone());
        }
        if names_agent && !name.starts_with(provider.label()) {
            spoken.insert(0, provider.label().to_owned());
        }
        let quiet = || cosmic::theme::Text::Custom(design::secondary_text);
        let figure =
            |text: String| design::body(text).wrapping(cosmic::iced::widget::text::Wrapping::None);

        let lead = account.headline(now).filter(|_| read);
        let (amount, resets) = match &stopped {
            Some(stopped) => (
                stopped.words.to_owned(),
                stopped
                    .back
                    .map(|back| account::format_remaining(unix_seconds(back) - unix_seconds(now))),
            ),
            None => (
                match lead.filter(|_| summary.usage_fraction.is_some()) {
                    Some(window) => usage_figure(window.used, mode).text,
                    None => summary.text.clone(),
                },
                lead.filter(|window| {
                    window
                        .resets_at
                        .is_some_and(|resets_at| resets_at > unix_seconds(now))
                })
                .and_then(|window| reset_countdown(window, now)),
            ),
        };
        let fraction = self.ring_fraction(account, stopped.as_ref());
        // The column's heading says which it is.
        let amount = match fraction {
            Some(_) => amount
                .strip_suffix(match mode {
                    AccountUsageDisplay::Left => " left",
                    AccountUsageDisplay::Used => " used",
                })
                .map(str::to_owned)
                .unwrap_or(amount),
            None => amount,
        };
        let amount: Element<'a, Message> = figure(amount)
            .class(if stopped.is_none() && !summary.known {
                quiet()
            } else {
                match summary.tone.text_class() {
                    // As strong as the name it is read with.
                    cosmic::theme::Text::Default => full_ink(),
                    class => class,
                }
            })
            .into();
        let (amount_width, resets_width) = column_widths();
        let figures: Element<'a, Message> = match fraction {
            Some(fraction) => widget::row::with_children(vec![
                widget::container(
                    widget::row::with_children(vec![
                        crate::ui_controls::budget_radial_toned(fraction, summary.tone.ring_tone()),
                        amount,
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                )
                .width(amount_width)
                .into(),
                widget::container(figure(resets.unwrap_or_default()).class(quiet()))
                    .width(resets_width)
                    .into(),
            ])
            .spacing(design::list::GAP)
            .align_y(Alignment::Center)
            .into(),
            // Words in place of a figure run on into the empty column.
            None => widget::container(amount)
                .width(amount_width + design::list::GAP + resets_width)
                .into(),
        };

        // What the columns leave out: which limit it is where the heading
        // doesn't say, a shorter one next to its end, and how old the figures are.
        let mut notes: Vec<String> = Vec::new();
        if stopped.is_none() {
            notes.extend(window.filter(|_| !weekly).map(str::to_owned));
            notes.extend(
                shorter
                    .filter(|shorter| shorter.warns)
                    .map(|shorter| shorter.text),
            );
        } else if let Some(lead) = lead.filter(|lead| !weekly && lead.used >= 1.0) {
            notes.push(account::summary_label(lead).to_owned());
        } else if let Some(lead) = lead.filter(|lead| lead.used < 1.0)
            && let Some((spent, account::ShorterState::Out)) = account
                .usage()
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.summary(now).shorter)
        {
            // Out for hours, under a heading that says the week.
            notes.push(format!("{} limit is out", account::window_name(spent)));
            notes.push(format!(
                "{}: {}",
                account::summary_label(lead),
                usage_figure(lead.used, mode).text
            ));
        }
        if read
            && let Some(age) = lead
                .zip(account.usage().snapshot.as_ref())
                .and_then(|(window, snapshot)| updated(snapshot, window, now))
        {
            notes.push(age);
        }
        let tip = self.account_tip(account, now);
        let mut row = crate::ui_controls::list_row(None, name.clone())
            .label(account_name(name).width(Length::Fill))
            .trailing(figures);
        if names_agent {
            row = row.icon_element(agent_icon(provider));
        }
        if !notes.is_empty() {
            let mut note = notes.join(" · ");
            // It starts the line, whichever part does.
            if let Some(first) = note.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            row = row.caption(note);
        }
        crate::interaction::tooltip(
            row.menu()
                .name(spoken.join(", "))
                .description(tip.plain())
                .on_press(Message::AccountUi(Action::Popover(Some(
                    account.id.clone(),
                )))),
            tip,
        )
    }
}

/// Whether `account`'s figures say anything of it: those for a home that has
/// gone, or another login's, don't.
fn reads(state: &State, account: &AccountState) -> bool {
    account.usage().present && state.login_conflict(account).is_none()
}

/// The control in the popup that says where new chats of `provider` start.
fn new_chats_id(provider: Provider) -> widget::Id {
    widget::Id::from(format!("accounts.new-chats.{}", provider.executable()))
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

/// What a list of accounts running low is called: with "or signed out"
/// where one of them is.
fn running_low_heading(accounts: &[&AccountState]) -> &'static str {
    let signed_out = accounts.iter().any(|account| {
        account
            .usage()
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin)
    });
    if signed_out {
        "Running low or signed out"
    } else {
        "Running low"
    }
}

/// The popup list's heading, with the icon of the agent it is about and the
/// way to the Accounts pane.
fn popover_heading<'a>(provider: Option<Provider>, title: &'static str) -> Element<'a, Message> {
    let mut items: Vec<Element<'a, Message>> = Vec::new();
    items.extend(provider.map(agent_icon));
    items.push(
        widget::container(
            design::heading(title)
                .font(design::section_heading_font())
                .class(full_ink()),
        )
        .width(Length::Fill)
        .into(),
    );
    items.push(
        crate::ui_controls::icon_button(Icon::PopOut, "Manage accounts")
            .on_press(Message::AccountUi(Action::OpenPane))
            .into(),
    );
    widget::container(
        widget::row::with_children(items)
            .spacing(design::list::GAP)
            .align_y(Alignment::Center),
    )
    .padding(Padding {
        left: design::list::INSET,
        // The glyph, not the target around it, ends where the rows' content
        // does.
        right: design::list::BUTTON_INSET,
        ..Padding::ZERO
    })
    .into()
}

/// The ink of a row's name, for the text that is read with it.
fn full_ink() -> cosmic::theme::Text {
    cosmic::theme::Text::Custom(|theme| cosmic::iced::widget::text::Style {
        color: Some(theme.current_container().on.into()),
        ..Default::default()
    })
}

fn quiet_line<'a>(text: &'static str) -> Element<'a, Message> {
    one_line(text)
        .class(cosmic::theme::Text::Custom(design::secondary_text))
        .into()
}

/// What the rows' columns are, over where each starts.
fn column_headings<'a>(mode: AccountUsageDisplay, weekly: bool) -> Element<'a, Message> {
    let (amount_width, resets_width) = column_widths();
    widget::container(
        widget::row::with_children(vec![
            iced::widget::Space::new().width(Length::Fill).into(),
            widget::container(quiet_line(match (mode, weekly) {
                (AccountUsageDisplay::Left, true) => "Weekly limit left",
                (AccountUsageDisplay::Used, true) => "Weekly limit used",
                (AccountUsageDisplay::Left, false) => "Limit left",
                (AccountUsageDisplay::Used, false) => "Limit used",
            }))
            .width(amount_width)
            .into(),
            widget::container(quiet_line("Resets in"))
                .width(resets_width)
                .into(),
        ])
        .spacing(design::list::GAP),
    )
    .padding(Padding {
        top: 0.0,
        right: design::list::INSET,
        bottom: space::XXS,
        left: design::list::INSET,
    })
    .into()
}

/// Names the agent of the rows beneath it in the popup's list.
fn list_heading<'a>(provider: Provider) -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(vec![
            agent_icon(provider),
            design::section_heading(provider.label())
                .width(Length::Fill)
                .into(),
        ])
        .spacing(design::list::GAP)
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

/// An agent's icon in the column rows have theirs in.
fn agent_icon<'a>(provider: Provider) -> Element<'a, Message> {
    widget::container(
        widget::icon(crate::ui_controls::provider_icon(provider)).size(design::ROW_ICON_SIZE),
    )
    .center_x(Length::Fixed(design::list::ICON))
    .into()
}

#[cfg(test)]
mod tests;
