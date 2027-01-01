//! The rows of bots, the sidebar's Bots section (above Projects) and the
//! in-place Bot Mode view.
//!
//! A bot that works in one project is a row of that project. The section has
//! the others. Its pinned bots appear as crisp `ROW_HEIGHT` rows in the main sidebar with
//! circular identity chips to distinguish persistent teammates from square
//! project repositories. Clicking "More bots" (or the Bots heading) switches
//! the sidebar itself into Bot Mode rather than opening an inner sidebar.

use super::*;
use crate::{
    automations::builtin,
    bot::{BotAction, End, Query},
};
use cosmic::{
    iced::{Background, Border, Color},
    widget::menu::{Item, items},
};

const BOT_CHIP_EXPANDED: f32 = 18.0;
const BOT_CHIP_RAIL: f32 = rail::PROJECT_CHIP;
/// How many bots the section lists before they scroll.
const LISTED_AT_ONCE: usize = 6;

/// How many bots a mark stands for, for the tip and the name of what has it.
fn need_a_look(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 needs a look".to_owned()),
        count => Some(format!("{count} need a look")),
    }
}

/// Accessible label for the Bots section heading, with how many need a look.
fn bots_heading_label(attention: usize) -> String {
    match need_a_look(attention) {
        Some(look) => format!("Bots, {look}"),
        None => "Bots".to_owned(),
    }
}

/// Computes two-letter initials for a bot's circular avatar from the first
/// alphanumeric character of its first two words (e.g. `WhatsApp Bot` -> `WB`,
/// `Merged worktree check` -> `MW`), falling back to `project_identity(name).0`
/// for single-word or non-word names.
pub(super) fn bot_initials(name: &str) -> String {
    let mut word_initials = name
        .split_whitespace()
        .filter_map(|word| word.chars().find(|ch| ch.is_alphanumeric()));
    match (word_initials.next(), word_initials.next()) {
        (Some(first), Some(second)) => format!("{first}{second}").to_uppercase(),
        _ => project_identity(name).0,
    }
}

/// Circular identity chip for a bot: initials on a deterministic dark color,
/// contrasting with projects' rounded-square chips.
pub fn bot_chip<'a, Message: 'a>(name: &str, size: f32, muted: bool) -> Element<'a, Message> {
    let (_, color) = project_identity(name);
    let initials = bot_initials(name);
    let text_size = if size >= 20.0 {
        design::text_caption()
    } else {
        9.5
    };
    widget::container(
        widget::text(initials)
            .size(text_size)
            .font(design::heading_font())
            .wrapping(cosmic::iced::widget::text::Wrapping::None),
    )
    .center_x(Length::Fixed(size))
    .center_y(Length::Fixed(size))
    .class(theme::Container::custom(move |theme| {
        let (fill, ink) = match (muted, theme.cosmic().is_dark) {
            (false, _) => (color, Color::WHITE),
            (true, true) => (color.scale_alpha(0.5), Color::WHITE.scale_alpha(0.7)),
            // White fades into a pale fill, and its own dark color doesn't.
            (true, false) => (color.scale_alpha(0.15), color),
        };
        widget::container::Style {
            background: Some(Background::Color(fill)),
            text_color: Some(ink),
            border: Border {
                radius: (size / 2.0).into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }))
    .into()
}

/// Whether a search finds a bot by its name, where it runs, what starts it or
/// how it stands.
pub(super) fn bot_matches(bot: &SidebarBot, query: &Query) -> bool {
    query.finds(
        [&*bot.name, &*bot.trigger_summary, &*bot.facts],
        bot.states.iter().map(String::as_str),
    )
}

/// What a bot's row says at its end: nothing while it is on and needs nobody.
fn bot_end(bot: &SidebarBot, modal_open: bool) -> Option<Element<'static, SidebarAction>> {
    // The row's tip already says why, so nothing here has one of its own.
    let says = |text: &'static str,
                ink: fn(&cosmic::Theme) -> cosmic::iced::widget::text::Style| {
        design::caption(text).class(theme::Text::Custom(ink)).into()
    };
    match (bot.end, bot_rail_badges(bot).news) {
        (Some(End::WaitsForInput), _) => Some(says("Waiting", design::warning_text)),
        (Some(End::Failed), _) => Some(says("Failed", design::destructive_text)),
        (Some(end @ (End::Paused | End::Off)), None) => Some(paused(bot, end, modal_open)),
        (Some(end @ (End::Paused | End::Off)), Some(news)) => Some(
            widget::row::with_children(vec![news_mark(news), paused(bot, end, modal_open)])
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .into(),
        ),
        (_, None) if bot.working => Some(crate::ui_controls::activity_spinner(
            f32::from(design::ROW_ICON_SIZE),
            design::activity_color,
        )),
        (_, Some(news)) => Some(news_mark(news)),
        // Its tip says for what. Nothing is asked of the person.
        (Some(End::WaitsItsTurn), None) => Some(says("Waiting", design::muted_text)),
        (None, None) => None,
    }
}

/// Room for what [`bot_end`] says of `bot`, laid out as that is, with nothing
/// to see or press.
fn bot_end_room(bot: &SidebarBot) -> Option<Element<'static, SidebarAction>> {
    let says = |text: &'static str| -> Element<'static, SidebarAction> {
        design::caption(text)
            .class(theme::Text::Color(Color::TRANSPARENT))
            .into()
    };
    let mark = || widget::Space::new().width(f32::from(design::ROW_ICON_SIZE));
    let news = bot_rail_badges(bot).news;
    match bot.end {
        Some(End::WaitsForInput) => Some(says("Waiting")),
        Some(End::Failed) => Some(says("Failed")),
        Some(end @ (End::Paused | End::Off)) => {
            let label = widget::container(says(end.off_label().unwrap_or_default()))
                .padding([0.0, space::XS]);
            Some(
                widget::row::with_capacity(2)
                    .push_maybe(news.map(|_| mark()))
                    .push(label)
                    .spacing(space::XXS)
                    .into(),
            )
        }
        _ if bot.working || news.is_some() => Some(mark().into()),
        Some(End::WaitsItsTurn) => Some(says("Waiting")),
        None => None,
    }
}

/// Focus ID of the button in a bot's row that pins or unpins it.
pub(super) fn pin_focus_id(id: uuid::Uuid) -> Id {
    entity_id("bot.pin", id)
}

/// Lists a bot over the projects, or no longer.
fn pin(bot: &SidebarBot, modal_open: bool) -> Element<'static, SidebarAction> {
    let does = pin_label(bot.pinned);
    let toggle = SidebarAction::TogglePinBot {
        id: bot.id,
        pinned: !bot.pinned,
    };
    let button = centered_icon_button(Icon::Pin, ICON_CONTROL_SIZE, WORKTREE_ROW_HEIGHT)
        .class(sidebar_button_style(false))
        .id(pin_focus_id(bot.id))
        .name(format!("{does} {}", bot.name))
        .on_press_maybe(gated(toggle, modal_open));
    // The row goes to the other group, and another bot's comes under the
    // pointer: the rest of a double click or a held Enter isn't for that one.
    crate::interaction::space_presses(crate::interaction::closes_whole(
        entity_id("bot.pin.press", format!("{}.{}", bot.id, bot.pinned)),
        crate::interaction::presses_once(crate::interaction::tooltip(button, does)),
    ))
}

/// What pressing the pin of a bot does.
const fn pin_label(pinned: bool) -> &'static str {
    if pinned { "Unpin" } else { "Pin" }
}

/// Focus ID of a bot's row.
pub fn bot_row_focus_id(id: uuid::Uuid) -> Id {
    entity_id("bot.open", id)
}

/// Focus ID of the button that says a bot is paused.
fn paused_focus_id(id: uuid::Uuid) -> Id {
    entity_id("bot.paused", id)
}

/// What says a bot is off, and turns it on.
fn paused(bot: &SidebarBot, end: End, modal_open: bool) -> Element<'static, SidebarAction> {
    let refused = bot.offers.enable_refused();
    let enable = SidebarAction::Bots(BotsAction::Do {
        id: bot.id,
        revision: bot.revision,
        action: BotAction::Enable,
    });
    let label = end.off_label().unwrap_or_default();
    let button = button::custom(
        widget::container(design::caption(label))
            .class(design::transparent())
            .center_y(Length::Fill),
    )
    .name(format!(
        "{label}. {} {}",
        BotAction::Enable.label(),
        bot.name
    ))
    .id(paused_focus_id(bot.id))
    .class(crate::ui_controls::button::secondary_class())
    .padding([0.0, space::XS])
    .height(design::line_body())
    .on_press_maybe(gated(enable, modal_open || refused.is_some()));
    let button = match refused {
        Some(reason) => crate::interaction::disabled_tooltip(button, reason),
        None => crate::interaction::tooltip(button, BotAction::Enable.label()),
    };
    // Its press may open the bot's page, whose own button takes a press of its
    // own: neither a double click nor a held Enter goes on to that. Space
    // presses it rather than the row around it.
    crate::interaction::space_presses(crate::interaction::closes_whole(
        entity_id("bot.paused.press", format!("{}.{}", bot.id, bot.selected)),
        crate::interaction::presses_once(button),
    ))
}

/// What marks a bot: that it waits for the person, went wrong or was paused
/// by cagents, until that is seen to, or that something about it is new. One
/// the person paused themselves has no mark for that.
pub(super) fn bot_rail_badges(bot: &SidebarBot) -> rail::Badges {
    let news = match (bot.end, &bot.warning) {
        (Some(End::WaitsForInput), _) => Some(rail::News::Agent(AttentionState::Waiting)),
        (_, Some(warning)) if warning.failed => Some(rail::News::Agent(AttentionState::Failed)),
        (_, Some(_)) => Some(rail::News::Warning),
        // As in a chat's row, work under way comes before what is new.
        _ => (bot.marked_for_notice() || bot.unread && !bot.working).then_some(rail::News::Unread),
    };
    let activity = bot.working.then_some(rail::Activity::Agent);
    rail::Badges { news, activity }
}

/// How much `news` asks of the person beside other news. An agent's states
/// keep their order. A problem with the row itself yields only to an agent
/// that waits, and what goes on by itself yields to any news.
fn urgency(news: rail::News) -> u8 {
    match news {
        rail::News::Agent(state) => match state {
            AttentionState::Approval
            | AttentionState::Plan
            | AttentionState::Question
            | AttentionState::Waiting => 5,
            AttentionState::Failed | AttentionState::Limited => 3,
            AttentionState::Unconfirmed => 2,
            AttentionState::Unread => 1,
            AttentionState::Working | AttentionState::UsageWait | AttentionState::Background => 0,
        },
        rail::News::Warning => 4,
        rail::News::Unread => 1,
        rail::News::Count(_) => 0,
    }
}

/// The one mark for all of `bots`: the most pressing of their own.
fn most_pressing<'a>(bots: impl Iterator<Item = &'a SidebarBot>) -> Option<rail::News> {
    bots.filter_map(|bot| bot_rail_badges(bot).news)
        .max_by_key(|news| urgency(*news))
}

/// What the rows of a folded project's `bots` are marked for, if that is more
/// pressing than what else the project `shows`.
pub(super) fn folded_news(bots: &[&SidebarBot], shows: rail::Badges) -> Option<rail::News> {
    most_pressing(bots.iter().copied())
        .filter(|news| shows.news.is_none_or(|own| urgency(*news) > urgency(own)))
}

/// How many of a folded project's `bots` are marked, for its tip and its name.
pub(super) fn folded_need(bots: &[&SidebarBot]) -> Option<String> {
    match marked(bots.iter().copied()) {
        0 => None,
        1 => Some("1 bot needs a look".to_owned()),
        count => Some(format!("{count} bots need a look")),
    }
}

/// How many of `bots` have a mark of their own.
fn marked<'a>(bots: impl Iterator<Item = &'a SidebarBot>) -> usize {
    bots.filter(|bot| bot_rail_badges(bot).news.is_some())
        .count()
}

/// How many of the `noticed` things nobody has looked at none of `bots` tells.
/// A row tells what its notice says and that its last run failed.
fn told_by_no_row(bots: &[SidebarBot], noticed: usize) -> usize {
    let told = bots.iter().map(|bot| {
        let failed = bot.warning.as_ref().is_some_and(|warning| warning.failed);
        usize::from(bot.notice.is_some()) + usize::from(failed)
    });
    noticed.saturating_sub(told.sum())
}

/// What marks the section's heading: the most pressing mark of the rows that
/// are `folded` away or, `listed` where they scroll, may be out of sight. Else
/// each row says what it needs itself, and the heading only that none says some
/// of what was `noticed`.
pub(super) fn heading_news(
    bots: &[SidebarBot],
    listed: &[&SidebarBot],
    folded: bool,
    noticed: usize,
) -> Option<rail::News> {
    let news = if folded {
        most_pressing(bots.iter().filter(|bot| bot.project.is_none()))
    } else if listed.len() > LISTED_AT_ONCE {
        most_pressing(listed.iter().copied())
    } else {
        None
    };
    news.or_else(|| (told_by_no_row(bots, noticed) > 0).then_some(rail::News::Unread))
}

/// `news` as the expanded sidebar draws it.
pub(super) fn news_mark(news: rail::News) -> Element<'static, SidebarAction> {
    match news {
        rail::News::Warning => widget::icon(Icon::Warning.handle())
            .size(design::ROW_ICON_SIZE)
            .class(theme::Svg::custom(|theme| {
                cosmic::iced::widget::svg::Style {
                    color: Some(design::warning_color(theme)),
                }
            }))
            .into(),
        rail::News::Agent(state) => attention_mark(state, design::ROW_ICON_SIZE),
        rail::News::Unread | rail::News::Count(_) => {
            attention_mark(AttentionState::Unread, design::ROW_ICON_SIZE)
        }
    }
}

/// What a row is and how it stands, in one line for its tip and its name.
/// The tip of a row leaves out what it has `shown`, such as "Paused".
fn bot_tooltip(bot: &SidebarBot, shown: Option<&str>) -> String {
    let mut parts = vec![bot.name.as_str()];
    parts.extend(
        bot.facts
            .split(" · ")
            .filter(|fact| !fact.is_empty() && Some(*fact) != shown),
    );
    if bot.working {
        parts.push("Running");
    }
    // The facts tell of its last run, and a chat may ask something after that.
    let waits = crate::automations::FiringState::Waiting.label();
    if bot.end == Some(End::WaitsForInput) && !bot.facts.contains(waits) {
        parts.push(waits);
    }
    parts.extend(
        bot.warning
            .as_ref()
            .map(|warning| warning.reason.as_str())
            // What it waits for is among the facts.
            .filter(|reason| !bot.facts.contains(reason)),
    );
    // Beside a warning it says the same again, or what can wait until that is
    // dealt with.
    parts.extend(bot.notice.as_deref().filter(|_| bot.warning.is_none()));
    if bot.unread && bot_rail_badges(bot).news == Some(rail::News::Unread) {
        parts.push("Unread");
    }
    parts.join(" · ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BotMenuAction {
    Do {
        id: uuid::Uuid,
        revision: u64,
        action: BotAction,
    },
    TogglePin {
        id: uuid::Uuid,
        pinned: bool,
    },
}

impl widget::menu::Action for BotMenuAction {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match *self {
            Self::Do {
                id,
                revision,
                action,
            } => SidebarAction::Bots(BotsAction::Do {
                id,
                revision,
                action,
            }),
            Self::TogglePin { id, pinned } => SidebarAction::TogglePinBot { id, pinned },
        }
    }
}

/// What a right-click on a bot's row offers.
///
/// Pinning is for the Bots section. A project's bot always has its row.
pub(super) fn bot_menu(bot: &SidebarBot) -> Vec<Item<BotMenuAction, &'static str>> {
    let (id, pinned) = (bot.id, bot.pinned);
    let mut entries = Vec::with_capacity(8);
    for (action, offered) in bot.offers.listed() {
        match action {
            BotAction::Duplicate => {
                entries.push(Item::Divider);
                if bot.project.is_none() {
                    entries.push(Item::Button(
                        pin_label(pinned),
                        Some(Icon::Pin.handle()),
                        BotMenuAction::TogglePin {
                            id,
                            pinned: !pinned,
                        },
                    ));
                }
            }
            BotAction::Remove => entries.push(Item::Divider),
            _ => {}
        }
        let item = if offered {
            Item::Button
        } else {
            Item::ButtonDisabled
        };
        entries.push(item(
            action.label(),
            Some(action.icon().handle()),
            BotMenuAction::Do {
                id,
                revision: bot.revision,
                action,
            },
        ));
    }
    entries
}

fn with_bot_context_menu(
    content: Element<'static, SidebarAction>,
    bot: &SidebarBot,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    if modal_open {
        return content;
    }
    let bot = bot.clone();
    crate::interaction::context_menu_lazy(content, move || items(&HashMap::new(), bot_menu(&bot)))
}

/// The room a bot's name keeps from the project named after it.
const NAME_KEEPS: f32 = 120.0;

/// [`bot_row_listed`], for a bot that is listed for what it is now.
pub(super) fn bot_row(
    bot: &SidebarBot,
    query: &str,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    bot_row_listed(bot, Listing::Live, None, query, compact, modal_open)
}

/// A bot's row, which is the same under its project and among the bots. Unless
/// `compact`, it shows its pin on hover and focus where a bot can be pinned,
/// and `project` after a name that doesn't tell it from another.
pub(super) fn bot_row_listed(
    bot: &SidebarBot,
    listing: Listing,
    project: Option<&str>,
    query: &str,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    // Its page tells what it is marked for, and its chat opens only then. That
    // takes a press of its own, not the second of a double click.
    let mount = |control| {
        crate::interaction::closes_whole(
            entity_id(
                "bot.open.press",
                format!("{}.{}", bot.id, bot.marked_for_notice()),
            ),
            grid.mount(control),
        )
    };
    let badges = bot_rail_badges(bot);
    let muted = listing != Listing::Live
        || bot.end.is_some_and(|end| end.off_label().is_some()) && badges.news.is_none();
    let tip = bot_tooltip(bot, None);
    let name = format!("{tip}{}", listing.accessible_suffix());
    if compact {
        let chip = bot_chip(&bot.name, BOT_CHIP_RAIL, muted);
        let control = grid
            .control(grid.rail(chip, badges), bot.selected)
            .id(bot_row_focus_id(bot.id))
            .name(name)
            .on_press_maybe(gated(SidebarAction::OpenBot(bot.id), modal_open))
            .acts_on_press(true);
        return with_bot_context_menu(
            mount(crate::interaction::tooltip_beside(control, tip)),
            bot,
            modal_open,
        );
    }

    let ink = if muted {
        RowInk::Muted
    } else if bot.selected || bot.working || badges.news.is_some() {
        RowInk::Full
    } else {
        RowInk::Idle
    };
    let shown = NameShown::default();
    let label = shown
        .text(search_text(
            &bot.name,
            query,
            child_row_text_size(),
            ink.text_class(),
            TitleWeight::Row,
        ))
        .width(Length::Fill);
    let label = match project {
        Some(project) => crate::ui_controls::trailing_apart(
            label,
            crate::ui_controls::fade_text(project.to_owned())
                .size(design::text_description())
                .class(theme::Text::Custom(design::muted_text)),
            space::S,
            NAME_KEEPS,
        ),
        None => label.into(),
    };
    let chip = bot_chip(&bot.name, BOT_CHIP_EXPANDED, muted);
    let row_content = grid.content(chip, Some(label), bot_end(bot, modal_open));
    let control = grid
        .control(row_content, bot.selected)
        .id(bot_row_focus_id(bot.id))
        .name(name)
        .on_press_maybe(gated(SidebarAction::OpenBot(bot.id), modal_open))
        .acts_on_press(true);
    let mut row = mount(beyond_name(
        control,
        shown,
        bot.name.clone(),
        bot_tooltip(bot, bot.end.and_then(End::off_label)),
        String::new(),
    ));
    // One with its row under a project is always listed there.
    if bot.project.is_none() {
        // What the row says at its end is why a person looks at it, and turns
        // the bot on: the pin stands before that.
        let controls = vec![pin(bot, modal_open)];
        row = match bot_end_room(bot) {
            Some(room) => with_controls_before_end(row, controls, grid, bot.selected, room),
            None => with_end_controls(row, controls, grid, bot.selected, false, 0.0),
        };
    }
    with_bot_context_menu(row, bot, modal_open)
}

/// Focus ID for the expanded Bots section heading.
pub fn bots_heading_focus_id() -> Id {
    stable_id("bots.heading")
}

/// Focus ID for the compact rail "More bots" control.
pub fn bots_more_focus_id() -> Id {
    stable_id("bots.more")
}

/// Whether the person pinned a bot to the section. The pin of one that has its
/// row under a project says nothing.
fn pinned_over_projects(bot: &SidebarBot) -> bool {
    bot.pinned && bot.project.is_none()
}

/// Whether a bot of the section has a row over the projects: a pinned one, and
/// the one the person is with, so that where they are is always marked.
fn stands_over_projects(bot: &SidebarBot) -> bool {
    bot.pinned || bot.selected
}

/// The Bots section rendered above Projects in the normal sidebar (expanded or
/// compact rail).
pub(super) fn section(
    bots: &[SidebarBot],
    nav: &NavigationListState,
    automation_attention: usize,
    compact: bool,
    modal_open: bool,
) -> Option<Element<'static, SidebarAction>> {
    let attention_mode = nav.filter == SidebarFilter::Attention;
    let searching = !compact && nav.controls_expanded && !nav.query.trim().is_empty();
    let search_query = Query::new(if searching { &nav.query } else { "" });

    // Those of a project have their rows there.
    let own = || bots.iter().filter(|bot| bot.project.is_none());
    let listed: Vec<&SidebarBot> = own()
        .filter(|bot| {
            if searching {
                bot_matches(bot, &search_query) && (!attention_mode || bot.needs_attention())
            } else if attention_mode {
                bot.needs_attention()
            } else {
                stands_over_projects(bot)
            }
        })
        .collect();

    let unlisted = || own().filter(|bot| !stands_over_projects(bot));
    let unlisted_count = unlisted().count();
    let unlisted_news = most_pressing(unlisted());
    let only_noticed = told_by_no_row(bots, automation_attention);

    // When filtering by Attention or searching with no matching bots, don't
    // occupy empty space above Projects.
    if (attention_mode || searching) && listed.is_empty() {
        return None;
    }

    let collapsed = nav.bots_collapsed && !attention_mode && !searching;
    // Where the person is is marked on the bot's row; without one in view, or
    // on what concerns every bot, it is marked on what the rows are under.
    // One under its project is marked there.
    let here = nav.among_bots
        && match bots.iter().find(|bot| bot.selected) {
            Some(bot) => {
                bot.project.is_none()
                    && ((collapsed && !compact) || listed.iter().all(|bot| !bot.selected))
            }
            None => true,
        };

    if compact {
        let mut cells: Vec<Element<'static, SidebarAction>> = Vec::with_capacity(listed.len() + 1);
        for bot in &listed {
            cells.push(bot_row(bot, "", true, modal_open));
        }
        if !attention_mode {
            // The cells above say what their own bots need.
            let attention = marked(unlisted()) + only_noticed;
            let label = if attention > 0 {
                bots_heading_label(attention)
            } else if unlisted_count > 0 {
                format!("All bots ({unlisted_count} more)")
            } else {
                "Bots".to_owned()
            };
            let badges = rail::Badges {
                news: unlisted_news
                    .or_else(|| heading_news(bots, &[], false, automation_attention)),
                activity: None,
            };
            let grid = RowGrid::child(true);
            let more = grid
                .control(
                    grid.rail(Icon::More.handle().icon().size(rail::CHILD_GLYPH), badges),
                    here,
                )
                .id(bots_more_focus_id())
                .name(label.clone())
                .on_press_maybe(gated(SidebarAction::EnterBotMode, modal_open));
            cells.push(grid.mount(crate::interaction::tooltip_beside(more, label)));
        }
        return Some(rail::group(
            widget::column::with_children(cells)
                .align_x(Alignment::Center)
                .width(Length::Fill)
                .into(),
            !listed.is_empty(),
        ));
    }

    let heading_name = bots_heading_label(marked(own()) + only_noticed);
    let mut heading_parts: Vec<Element<'static, SidebarAction>> =
        vec![design::heading("Bots").into()];
    if let Some(news) = heading_news(bots, &listed, collapsed, automation_attention) {
        heading_parts.push(crate::ui_controls::decorative(news_mark(news)));
    } else if collapsed && !listed.is_empty() {
        heading_parts.push(crate::ui_controls::decorative(
            crate::ui_controls::count_badge(listed.len().to_string(), Default::default()),
        ));
    }
    let heading_btn = cosmic::widget::button::custom(
        widget::row::with_children(heading_parts)
            .spacing(space::XS)
            .align_y(Alignment::Center),
    )
    .class(row_button_style::<false, false, false>(here))
    .selected(here)
    .current(here)
    .padding([2.0, space::XS])
    .name(heading_name.clone())
    .id(bots_heading_focus_id())
    .on_press_maybe(gated(SidebarAction::EnterBotMode, modal_open));

    let mut header_row: Vec<Element<'static, SidebarAction>> = vec![
        crate::interaction::tooltip(heading_btn, heading_name),
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .into(),
    ];
    if !attention_mode {
        header_row.push(icon_action(
            Icon::Plus,
            "New bot",
            gated(SidebarAction::NewBot { project: None }, modal_open),
            stable_id("bots.new"),
        ));
        if own().next().is_some() && !searching {
            header_row.push(icon_action(
                if collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                if collapsed {
                    "Expand Bots"
                } else {
                    "Collapse Bots"
                },
                gated(SidebarAction::ToggleBotsSection, modal_open),
                stable_id("bots.toggle"),
            ));
        }
    }

    let mut col = widget::column::with_capacity(4).width(Length::Fill).push(
        widget::row::with_children(header_row)
            .align_y(Alignment::Center)
            .spacing(space::XXS)
            .height(Length::Fixed(PROJECT_HEADER_HEIGHT))
            .width(Length::Fill),
    );

    let highlight_query = if searching { nav.query.as_str() } else { "" };
    if !collapsed {
        let scrolls = listed.len() > LISTED_AT_ONCE;
        let rows = listed
            .into_iter()
            .map(|bot| (bot.id, bot_row(bot, highlight_query, false, modal_open)))
            .collect::<Vec<_>>();
        let rows = crate::interaction::keyed_column(rows, 0.0, Length::Fill);
        if scrolls {
            col = col.push(
                widget::container(
                    widget::scrollable(rows)
                        .id(stable_id("bots.pinned.scroll"))
                        .direction(sidebar_scroll_direction())
                        .class(cosmic::style::iced::Scrollable::Minimal)
                        .width(Length::Fill),
                )
                .max_height(220.0)
                .width(Length::Fill),
            );
        } else {
            col = col.push(rows);
        }
        if !attention_mode && !searching && own().next().is_some() {
            let label_text = if unlisted_count > 0 {
                format!(
                    "{unlisted_count} more {}",
                    if unlisted_count == 1 { "bot" } else { "bots" }
                )
            } else {
                "All bots".to_owned()
            };
            let grid = RowGrid::child(false);
            let content = grid
                .content(
                    Icon::More
                        .handle()
                        .icon()
                        .size(CHILD_ROW_ICON_SIZE)
                        .class(theme::Svg::custom(|theme| {
                            cosmic::iced::widget::svg::Style {
                                color: Some(design::muted_icon_color(theme)),
                            }
                        })),
                    Some(
                        design::body(label_text.clone())
                            .class(theme::Text::Custom(design::muted_text))
                            .into(),
                    ),
                    unlisted_news.map(news_mark),
                )
                .push(
                    widget::container(
                        Icon::ChevronRight
                            .handle()
                            .icon()
                            .size(design::COMPACT_ICON_SIZE)
                            .class(theme::Svg::custom(|theme| {
                                cosmic::iced::widget::svg::Style {
                                    color: Some(design::muted_icon_color(theme)),
                                }
                            })),
                    )
                    .center_x(Length::Fixed(ROW_ICON_WIDTH))
                    .center_y(Length::Fill),
                );
            let look = need_a_look(marked(unlisted()));
            let name = match &look {
                Some(look) => format!("{label_text}, {look}, switch sidebar to Bots"),
                None => format!("{label_text}, switch sidebar to Bots"),
            };
            let more = grid
                .control(content, false)
                .id(bots_more_focus_id())
                .name(name)
                .on_press_maybe(gated(SidebarAction::EnterBotMode, modal_open));
            col = col.push(grid.mount(match look {
                Some(look) => crate::interaction::tooltip_beside(more, look),
                None => more.into(),
            }));
        }
    }

    Some(col.into())
}

/// Focus ID for the way back from Bot Mode.
pub fn bots_back_focus_id() -> Id {
    stable_id("bots.back")
}

/// Focus ID for the button that shows Bot Mode's filter.
pub fn bots_search_toggle_focus_id() -> Id {
    stable_id("bots.search.toggle")
}

/// Why there is nothing to export while no bot is listed.
pub(super) fn nothing_to_export(list: &BotList) -> &'static str {
    if list.complete() {
        "There are no bots to export"
    } else if list.failure.is_some() {
        "The bots couldn't be read"
    } else {
        "The bots are still being read"
    }
}

/// The button that writes the bots the list shows to a file: those its filter
/// finds, or all of them, listed yet or not.
fn export_shown(
    bots: &[SidebarBot],
    list: &BotList,
    nav: &NavigationListState,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let query = Query::new(&nav.bot_query);
    let (shown, label) = if query.is_empty() {
        (None, "Export all bots".to_owned())
    } else {
        let shown: Vec<_> = bots
            .iter()
            .filter(|bot| bot_matches(bot, &query))
            .map(|bot| bot.id)
            .collect();
        let label = match shown.len() {
            0 => "Export the bots shown".to_owned(),
            1 => "Export the bot shown".to_owned(),
            count => format!("Export the {count} bots shown"),
        };
        (Some(shown), label)
    };
    let nothing = if bots.is_empty() {
        Some(nothing_to_export(list))
    } else {
        shown
            .as_ref()
            .is_some_and(Vec::is_empty)
            .then_some("No bot is shown to export")
    };
    let export = SidebarAction::Bots(BotsAction::Export(shown));
    let button = crate::ui_controls::icon_button(Icon::Export, label)
        .id(stable_id("bots.export"))
        .on_press_maybe(gated(export, modal_open || nothing.is_some()));
    match nothing {
        Some(reason) => button.disabled_reason(reason).into(),
        None => button.into(),
    }
}

/// Header for the main sidebar when switched into Bot Mode.
pub(super) fn bot_mode_header(
    bots: &[SidebarBot],
    list: &BotList,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let new = icon_action(
        Icon::Plus,
        "New bot",
        gated(SidebarAction::NewBot { project: None }, modal_open),
        stable_id("bots.new"),
    );
    if compact {
        return window_gestures(
            widget::column::with_children(vec![
                icon_action(
                    Icon::ChevronLeft,
                    "Back to Projects",
                    gated(SidebarAction::ExitBotMode, modal_open),
                    bots_back_focus_id(),
                ),
                new,
            ])
            .align_x(Alignment::Center)
            .padding([space::XS, 0.0])
            .spacing(space::XS)
            .width(Length::Fill),
        );
    }

    let back = cosmic::widget::button::custom(
        widget::row::with_children(vec![
            Icon::ChevronLeft
                .handle()
                .icon()
                .size(design::ROW_ICON_SIZE)
                .into(),
            design::heading("Bots").into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
    )
    .class(row_button_style::<false, false, false>(false))
    .padding([2.0, space::XS])
    .name("Back to Projects")
    .id(bots_back_focus_id())
    .on_press_maybe(gated(SidebarAction::ExitBotMode, modal_open));

    let search = crate::ui_controls::icon_button(Icon::Search, "Filter bots")
        .selected(nav.bot_search_open)
        .id(bots_search_toggle_focus_id())
        .on_press_maybe(gated(
            SidebarAction::Bots(BotsAction::ToggleSearch),
            modal_open,
        ));
    let row = widget::row::with_children(vec![
        crate::interaction::tooltip(back, "Back to Projects"),
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .into(),
        search.into(),
        icon_action(
            Icon::Download,
            "Import bots",
            gated(SidebarAction::Bots(BotsAction::Import), modal_open),
            stable_id("bots.import"),
        ),
        export_shown(bots, list, nav, modal_open),
        new,
    ])
    .align_y(Alignment::Center)
    .spacing(space::XXS)
    .padding([0.0, space::XS])
    .height(Length::Fixed(HEADER_HEIGHT))
    .width(Length::Fill);
    window_gestures(row)
}

/// Focus ID for the Bot Mode filter input.
pub fn bot_search_focus_id() -> Id {
    stable_id("bots.search")
}

/// Filter input for Bot Mode (expanded sidebar only).
pub(super) fn bot_mode_search<'a>(
    bots: &'a [SidebarBot],
    list: &BotList,
    state: &'a SidebarState,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let mut input = crate::ui_controls::field::search("Filter bots", &state.nav.bot_query)
        .padding([crate::ui_controls::field::INSET_Y, ROW_GUTTER])
        .width(Length::Fill);
    if !modal_open {
        input = input.on_input(SidebarAction::BotSearchChanged);
        let query = Query::new(&state.nav.bot_query);
        // The first one listed.
        let first_action = list
            .requests
            .iter()
            .find(|request| request_matches(request, &query))
            .map(|request| SidebarAction::Bots(BotsAction::Review(request.id)))
            .or_else(|| {
                bots.iter()
                    .filter(|bot| pinned_over_projects(bot) && bot_matches(bot, &query))
                    .chain(
                        bots.iter()
                            .filter(|bot| !pinned_over_projects(bot) && bot_matches(bot, &query)),
                    )
                    .next()
                    .map(|bot| SidebarAction::OpenBot(bot.id))
            })
            .or_else(|| {
                let existing_builtins: HashSet<&str> = bots
                    .iter()
                    .filter_map(|bot| bot.builtin_key.as_deref())
                    .collect();
                builtin::KEYS
                    .iter()
                    .copied()
                    .filter(|_| list.complete() && list.takes_builtins)
                    .filter(|key| !existing_builtins.contains(*key))
                    .find(|key| query.finds(builtin::name(key), []))
                    .map(SidebarAction::AddBuiltinBot)
            });
        if let Some(action) = first_action {
            input = input.on_submit(move |_| action.clone());
        }
    }
    let empty = state.nav.bot_query.is_empty();
    crate::ui_controls::field::clearable_with_keys(
        input.id(bot_search_focus_id()),
        &state.nav.bot_query,
        gated(SidebarAction::BotSearchChanged(String::new()), modal_open),
        // Escape empties it, then puts it away.
        move |event| {
            (empty && !modal_open && crate::interaction::is_plain_escape(event))
                .then_some(SidebarAction::Bots(BotsAction::ToggleSearch))
        },
    )
}

/// What tells the rows of Bot Mode apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Row {
    Failure,
    Heading(&'static str),
    Request(uuid::Uuid),
    Bot(uuid::Uuid),
    More,
    Builtin(&'static str),
    None,
    Pages,
}

/// A row that opens one of the pages every bot shares.
fn page_row(
    page: BotsPage,
    list: &BotList,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let (icon, label, id) = match page {
        BotsPage::History => (Icon::History, "Run history", "bots.history"),
        BotsPage::Commands => (Icon::Command, "Commands", "bots.commands"),
    };
    let waiting = match page {
        BotsPage::Commands => list.command_requests,
        BotsPage::History => 0,
    };
    let asks = (waiting > 0).then_some(AttentionState::Approval);
    let name = if waiting > 0 {
        format!("{label}, {waiting} waiting for approval")
    } else {
        label.to_owned()
    };
    let selected = list.page == Some(page);
    let press = gated(SidebarAction::Bots(BotsAction::Open(page)), modal_open);
    let grid = RowGrid::child(compact);
    if compact {
        let badges = rail::Badges {
            news: asks.map(rail::News::Agent),
            activity: None,
        };
        let glyph = icon.handle().icon().size(rail::CHILD_GLYPH);
        let control = grid
            .control(grid.rail(glyph, badges), selected)
            .id(stable_id(id))
            .name(name.clone())
            .on_press_maybe(press)
            .acts_on_press(true);
        return grid.mount(crate::interaction::tooltip_beside(control, name));
    }
    let content = grid.content(
        icon.handle().icon().size(CHILD_ROW_ICON_SIZE),
        Some(design::body(label).into()),
        asks.map(|state| attention_mark(state, design::ROW_ICON_SIZE)),
    );
    let control = grid
        .control(content, selected)
        .id(stable_id(id))
        .name(name.clone())
        .on_press_maybe(press)
        .acts_on_press(true);
    grid.mount(if asks.is_some() {
        crate::interaction::tooltip_beside(control, format!("{waiting} waiting for approval"))
    } else {
        control.into()
    })
}

/// Why the list couldn't be read, with a way to read it again.
fn list_failure(why: &str, modal_open: bool) -> Element<'static, SidebarAction> {
    widget::column::with_children(vec![
        design::caption("Couldn't load bots").into(),
        design::caption(design::failure_cause(why).to_string())
            .class(theme::Text::Custom(design::muted_text))
            .into(),
        crate::ui_controls::button::secondary("Retry")
            .compact()
            .id(stable_id("bots.retry"))
            .on_press_maybe(gated(SidebarAction::Bots(BotsAction::Retry), modal_open))
            .into(),
    ])
    .spacing(space::XS)
    .padding(space::S)
    .into()
}

/// What of the list couldn't be read, in a line beside the bots that were,
/// with a way to read it again.
fn stale_list(
    says: &'static str,
    why: &str,
    retry: BotsAction,
    id: &'static str,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let says = crate::interaction::tooltip(
        design::caption(says).class(theme::Text::Custom(design::muted_text)),
        why.to_owned(),
    );
    widget::row::with_children(vec![
        widget::container(says).width(Length::Fill).into(),
        crate::ui_controls::button::secondary("Retry")
            .compact()
            .id(stable_id(id))
            .on_press_maybe(gated(SidebarAction::Bots(retry), modal_open))
            .into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .padding([space::XXS, space::XS])
    .into()
}

fn request_matches(request: &BotRequest, query: &Query) -> bool {
    query.finds([&*request.name, &*request.place], ["Waiting"])
}

/// A bot that an agent asked for.
fn request_row(
    request: &BotRequest,
    query: &str,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let tip = format!(
        "{} · {} · An agent asked for this bot",
        request.name, request.place
    );
    let shown = if compact {
        NameShown::none()
    } else {
        NameShown::default()
    };
    let content = if compact {
        grid.rail(
            Icon::Question.handle().icon().size(rail::CHILD_GLYPH),
            rail::Badges {
                news: Some(rail::News::Unread),
                activity: None,
            },
        )
    } else {
        grid.content(
            Icon::Question.handle().icon().size(CHILD_ROW_ICON_SIZE),
            Some(
                shown
                    .text(search_text(
                        &request.name,
                        query,
                        child_row_text_size(),
                        RowInk::Full.text_class(),
                        TitleWeight::Row,
                    ))
                    .width(Length::Fill)
                    .into(),
            ),
            None,
        )
    };
    let control = grid
        .control(content, false)
        .id(entity_id("bot.request", request.id))
        .name(format!("Review {tip}"))
        .on_press_maybe(gated(
            SidebarAction::Bots(BotsAction::Review(request.id)),
            modal_open,
        ));
    grid.mount(beyond_name(
        control,
        shown,
        request.name.to_string(),
        tip,
        String::new(),
    ))
}

/// Full scrollable bot list rendered in place of the Projects list when the
/// sidebar is in Bot Mode.
pub(super) fn bot_mode_list(
    bots: &[SidebarBot],
    projects: &[SidebarProject],
    list: &BotList,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let query = Query::new(if compact { "" } else { &nav.bot_query });
    let matching: Vec<&SidebarBot> = bots.iter().filter(|bot| bot_matches(bot, &query)).collect();
    let requests: Vec<&BotRequest> = list
        .requests
        .iter()
        .filter(|request| request_matches(request, &query))
        .collect();

    if compact {
        let mut cells: Vec<Element<'static, SidebarAction>> = requests
            .iter()
            .map(|request| request_row(request, "", true, modal_open))
            .collect();
        cells.extend(
            matching
                .iter()
                .map(|bot| bot_row(bot, "", true, modal_open)),
        );
        if list.failure.is_some() {
            cells.push(icon_action(
                Icon::Refresh,
                "Couldn't load bots. Retry",
                gated(SidebarAction::Bots(BotsAction::Retry), modal_open),
                stable_id("bots.retry"),
            ));
        }
        if list.more {
            cells.push(icon_action(
                Icon::More,
                if list.more_failure.is_some() {
                    "Couldn't load more bots. Retry"
                } else {
                    "Load more bots"
                },
                gated(SidebarAction::Bots(BotsAction::More), modal_open),
                stable_id("bots.load"),
            ));
        }
        let shown = !cells.is_empty();
        let tray = |cells, shown| {
            rail::group(
                widget::column::with_children(cells)
                    .align_x(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
                shown,
            )
        };
        let pages = [BotsPage::History, BotsPage::Commands]
            .map(|page| page_row(page, list, true, modal_open));
        return widget::scrollable(
            widget::container(
                widget::column::with_children(vec![
                    tray(cells, shown),
                    tray(pages.into_iter().collect(), false),
                ])
                .spacing(space::XS),
            )
            .padding(RowGrid::list_padding(true))
            .width(Length::Fill),
        )
        .id(stable_id("bots.scroll"))
        .direction(sidebar_scroll_direction())
        .class(cosmic::style::iced::Scrollable::Minimal)
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
    }

    let (pinned, more): (Vec<&SidebarBot>, Vec<&SidebarBot>) = matching
        .iter()
        .copied()
        .partition(|bot| pinned_over_projects(bot));
    let existing_builtins: HashSet<&str> = bots
        .iter()
        .filter_map(|bot| bot.builtin_key.as_deref())
        .collect();
    let templates: Vec<&'static str> = builtin::KEYS
        .iter()
        .copied()
        .filter(|key| list.complete() && !existing_builtins.contains(*key))
        .filter(|key| query.finds(builtin::name(key), []))
        .collect();

    // Of two with one name, the row says which project each works in.
    let mut names = HashSet::new();
    let repeated: HashSet<&str> = bots
        .iter()
        .map(|bot| bot.name.as_str())
        .filter(|name| !names.insert(*name))
        .collect();
    let row = |bot: &SidebarBot| {
        let project = bot
            .project
            .filter(|_| repeated.contains(bot.name.as_str()))
            .and_then(|id| projects.iter().find(|project| project.id == id))
            .map(|project| project.name.as_str());
        bot_row_listed(
            bot,
            Listing::Live,
            project,
            &nav.bot_query,
            false,
            modal_open,
        )
    };

    // Under a key each, so that a held press or the keyboard stays with its bot
    // as others come and go above it.
    let mut rows: Vec<(Row, Element<'static, SidebarAction>)> =
        Vec::with_capacity(pinned.len() + more.len() + templates.len() + requests.len() + 9);

    let note = |text: &'static str| -> Element<'static, SidebarAction> {
        widget::container(design::caption(text).class(theme::Text::Custom(design::muted_text)))
            .padding(space::M)
            .into()
    };
    let group_heading = |title: &'static str| -> Element<'static, SidebarAction> {
        widget::container(design::caption(title).class(theme::Text::Custom(design::muted_text)))
            .padding(Padding {
                top: space::S,
                right: space::XS,
                bottom: space::XXS,
                left: space::XS,
            })
            .into()
    };

    if let Some(why) = &list.failure {
        let says = if list.loaded {
            stale_list(
                "Couldn't refresh bots",
                why,
                BotsAction::Retry,
                "bots.retry",
                modal_open,
            )
        } else {
            list_failure(why, modal_open)
        };
        rows.push((Row::Failure, says));
    }
    if !requests.is_empty() {
        rows.push((
            Row::Heading("Waiting for approval"),
            group_heading("Waiting for approval"),
        ));
        for request in &requests {
            rows.push((
                Row::Request(request.id),
                request_row(request, &nav.bot_query, false, modal_open),
            ));
        }
    }
    let listed_pins = !pinned.is_empty();
    if listed_pins {
        rows.push((Row::Heading("Pinned"), group_heading("Pinned")));
        for bot in pinned {
            rows.push((Row::Bot(bot.id), row(bot)));
        }
    }
    if !more.is_empty() {
        // They are only more than what is grouped above them.
        if !requests.is_empty() || listed_pins {
            rows.push((Row::Heading("More bots"), group_heading("More bots")));
        }
        for bot in more {
            rows.push((Row::Bot(bot.id), row(bot)));
        }
    }
    let searches_rest = !query.is_empty() && list.reads_rest;
    // Reading the list again reads the rest of it as well.
    let more_failure = list
        .more_failure
        .as_ref()
        .filter(|_| list.more && list.failure.is_none());
    if let Some(why) = more_failure {
        rows.push((
            Row::More,
            stale_list(
                "Couldn't load more bots",
                why,
                BotsAction::More,
                "bots.load",
                modal_open,
            ),
        ));
    } else if list.more && !searches_rest && list.more_failure.is_none() {
        let grid = RowGrid::child(false);
        let content = grid.content(
            Icon::More.handle().icon().size(CHILD_ROW_ICON_SIZE),
            Some(
                design::body("Load more")
                    .class(theme::Text::Custom(design::muted_text))
                    .into(),
            ),
            None,
        );
        rows.push((
            Row::More,
            grid.mount(
                grid.control(content, false)
                    .id(stable_id("bots.load"))
                    .name("Load more bots")
                    .on_press_maybe(gated(SidebarAction::Bots(BotsAction::More), modal_open)),
            ),
        ));
    }
    if !templates.is_empty() {
        rows.push((Row::Heading("Built-in"), group_heading("Built-in")));
        for &key in &templates {
            let name = builtin::name(key).unwrap_or(key);
            let desc = builtin::description(key).unwrap_or("");
            let grid = RowGrid::child(false);
            let shown = NameShown::default();
            let label = shown
                .text(search_text(
                    name,
                    &nav.bot_query,
                    child_row_text_size(),
                    RowInk::Idle.text_class(),
                    TitleWeight::Row,
                ))
                .width(Length::Fill)
                .into();
            let content = grid.content(
                Icon::Plus.handle().icon().size(CHILD_ROW_ICON_SIZE),
                Some(label),
                None,
            );
            let control = grid
                .control(content, false)
                .id(entity_id("bot.builtin", key))
                .name(format!("Add {name}"))
                .on_press_maybe(gated(
                    SidebarAction::AddBuiltinBot(key),
                    modal_open || !list.takes_builtins,
                ));
            rows.push((
                Row::Builtin(key),
                grid.mount(if list.takes_builtins {
                    beyond_name(
                        control,
                        shown,
                        name.to_owned(),
                        format!("{name}\n{desc}"),
                        desc.to_owned(),
                    )
                } else {
                    crate::interaction::disabled_tooltip(control, "Open a project for it to run in")
                }),
            ));
        }
    }
    if searches_rest {
        rows.push((Row::None, note("Searching the rest of your bots…")));
    } else if matching.is_empty()
        && templates.is_empty()
        && requests.is_empty()
        && (list.loaded || list.failure.is_none())
    {
        rows.push((
            Row::None,
            note(if !list.loaded {
                "Loading bots…"
            } else if query.is_empty() {
                "No bots yet. Press + to add one."
            } else if list.more {
                "No matching bots among those loaded."
            } else {
                "No matching bots."
            }),
        ));
    }
    if query.is_empty() {
        rows.push((
            Row::Pages,
            widget::column::with_children(
                [BotsPage::History, BotsPage::Commands]
                    .map(|page| page_row(page, list, false, modal_open)),
            )
            .spacing(space::XXS)
            .padding(Padding::ZERO.top(space::S))
            .into(),
        ));
    }

    crate::interaction::overflow_fade_y(
        widget::scrollable(
            widget::container(crate::interaction::keyed_column(
                rows,
                space::XXS,
                Length::Fill,
            ))
            .padding(RowGrid::list_padding(false))
            .width(Length::Fill),
        )
        .id(stable_id("bots.scroll"))
        .direction(sidebar_scroll_direction())
        .class(cosmic::style::iced::Scrollable::Minimal)
        .width(Length::Fill)
        .height(Length::Fill),
        pane_fill,
    )
}
