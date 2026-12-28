//! The sidebar's Bots section (above Projects) and in-place Bot Mode view.
//!
//! Pinned bots appear as crisp `ROW_HEIGHT` rows in the main sidebar with
//! circular identity chips to distinguish persistent teammates from square
//! project repositories. Clicking "More bots" (or the Bots heading) switches
//! the sidebar itself into Bot Mode rather than opening an inner sidebar.

use super::*;
use crate::automations::builtin;
use cosmic::{
    iced::{Background, Border, Color},
    widget::menu::{Item, items},
};

const BOT_CHIP_EXPANDED: f32 = 18.0;
const BOT_CHIP_RAIL: f32 = rail::PROJECT_CHIP;

/// Accessible label for the Bots section heading with optional attention count.
pub(super) fn bots_heading_label(attention: usize) -> String {
    match attention {
        0 => "Bots".to_owned(),
        1 => "Bots, 1 needs a look".to_owned(),
        count => format!("Bots, {count} need a look"),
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
    let opacity = if muted { 0.5 } else { 1.0 };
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
    .class(theme::Container::custom(move |_| {
        widget::container::Style {
            background: Some(Background::Color(color.scale_alpha(opacity))),
            text_color: Some(Color::WHITE.scale_alpha(if muted { 0.7 } else { 1.0 })),
            border: Border {
                radius: (size / 2.0).into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }))
    .into()
}

/// Filters a bot against a folded search query.
fn bot_matches(bot: &SidebarBot, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    search_score(&fold(&bot.name), query).is_some()
        || search_score(&fold(&bot.trigger_summary), query).is_some()
}

/// What a bot row shows in its trailing status slot: quiet when idle.
fn bot_status(bot: &SidebarBot) -> Option<Element<'static, SidebarAction>> {
    // The row's outer tooltip already carries the warning reason, so keep the
    // icon itself free of nested tooltips.
    if let Some(warning) = &bot.warning {
        if warning.failed {
            return Some(attention_mark(
                AttentionState::Failed,
                design::ROW_ICON_SIZE,
            ));
        }
        return Some(
            widget::icon(Icon::Warning.handle())
                .size(design::ROW_ICON_SIZE)
                .class(theme::Svg::custom(|theme| {
                    cosmic::iced::widget::svg::Style {
                        color: Some(design::warning_color(theme)),
                    }
                }))
                .into(),
        );
    }
    if bot.working {
        return Some(crate::ui_controls::activity_spinner(
            f32::from(design::ROW_ICON_SIZE),
            design::activity_color,
        ));
    }
    if bot.unread > 0 {
        return Some(crate::ui_controls::decorative(
            crate::ui_controls::count_badge(
                rail::count_label(bot.unread),
                crate::ui_controls::CountTone::Neutral,
            ),
        ));
    }
    None
}

pub(super) fn bot_rail_badges(bot: &SidebarBot) -> rail::Badges {
    let news = if let Some(warning) = &bot.warning {
        Some(if warning.failed {
            rail::News::Agent(AttentionState::Failed)
        } else {
            rail::News::Warning
        })
    } else if bot.unread > 0 || bot.attention {
        Some(rail::News::Unread)
    } else {
        None
    };
    let activity = bot.working.then_some(rail::Activity::Agent);
    rail::Badges { news, activity }
}

fn bot_tooltip(bot: &SidebarBot) -> String {
    let mut parts = vec![bot.name.clone()];
    if let Some(warning) = &bot.warning {
        parts.push(warning.reason.clone());
    } else if !bot.enabled {
        parts.push("Paused".to_owned());
    } else if !bot.trigger_summary.is_empty() {
        parts.push(bot.trigger_summary.clone());
    }
    if bot.working {
        parts.push("Running".to_owned());
    } else if bot.unread > 0 {
        parts.push(format!("{} unread", bot.unread));
    }
    parts.join(" · ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BotMenuAction {
    Open(uuid::Uuid),
    TogglePin { id: uuid::Uuid, pinned: bool },
    EnterBotMode,
}

impl widget::menu::Action for BotMenuAction {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match *self {
            Self::Open(id) => SidebarAction::OpenBot(id),
            Self::TogglePin { id, pinned } => SidebarAction::TogglePinBot { id, pinned },
            Self::EnterBotMode => SidebarAction::EnterBotMode,
        }
    }
}

fn with_bot_context_menu(
    content: Element<'static, SidebarAction>,
    bot: &SidebarBot,
    modal_open: bool,
    in_bot_mode: bool,
) -> Element<'static, SidebarAction> {
    if modal_open {
        return content;
    }
    let id = bot.id;
    let pinned = bot.pinned;
    crate::interaction::context_menu_lazy(content, move || {
        let mut entries = vec![
            Item::Button(
                "Open".to_owned(),
                Some(Icon::Chat.handle()),
                BotMenuAction::Open(id),
            ),
            Item::Button(
                if pinned {
                    "Unpin from sidebar".to_owned()
                } else {
                    "Pin to sidebar".to_owned()
                },
                Some(if pinned {
                    Icon::Hide.handle()
                } else {
                    Icon::Plus.handle()
                }),
                BotMenuAction::TogglePin {
                    id,
                    pinned: !pinned,
                },
            ),
        ];
        if !in_bot_mode {
            entries.push(Item::Button(
                "Browse all bots".to_owned(),
                Some(Icon::More.handle()),
                BotMenuAction::EnterBotMode,
            ));
        }
        items(&HashMap::new(), entries)
    })
}

fn bot_row(
    bot: &SidebarBot,
    query: &str,
    compact: bool,
    modal_open: bool,
    in_bot_mode: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let muted = !bot.enabled && bot.warning.is_none();
    let tip = bot_tooltip(bot);
    if compact {
        let chip = bot_chip(&bot.name, BOT_CHIP_RAIL, muted);
        let control = grid
            .control(grid.rail(chip, bot_rail_badges(bot)), bot.selected)
            .id(entity_id("bot.open", bot.id))
            .name(tip.clone())
            .on_press_maybe(gated(SidebarAction::OpenBot(bot.id), modal_open));
        return with_bot_context_menu(
            grid.mount(crate::interaction::tooltip(control, tip)),
            bot,
            modal_open,
            in_bot_mode,
        );
    }

    let ink = if muted {
        RowInk::Muted
    } else if bot.selected || bot.working || bot.unread > 0 {
        RowInk::Full
    } else {
        RowInk::Idle
    };
    let label = search_label(
        &bot.name,
        query,
        child_row_text_size(),
        ink.text_class(),
        TitleWeight::Row,
    );
    let chip = bot_chip(&bot.name, BOT_CHIP_EXPANDED, muted);
    let row_content = grid.content(chip, Some(label), bot_status(bot));
    let control = grid
        .control(row_content, bot.selected)
        .id(entity_id("bot.open", bot.id))
        .name(tip.clone())
        .on_press_maybe(gated(SidebarAction::OpenBot(bot.id), modal_open));
    let mounted = if in_bot_mode {
        // Place the pin toggle beside the row button (never nested inside it)
        // so clicks and accessibility focus stay cleanly separated.
        let pin_btn = crate::ui_controls::icon_button(
            if bot.pinned { Icon::Check } else { Icon::Plus },
            if bot.pinned {
                "Unpin from sidebar"
            } else {
                "Pin to sidebar"
            },
        )
        .name(format!(
            "{} {} {} sidebar",
            if bot.pinned { "Unpin" } else { "Pin" },
            bot.name,
            if bot.pinned { "from" } else { "to" },
        ))
        .dense()
        .pressed(bot.pinned)
        .id(entity_id("bot.pin", bot.id))
        .on_press_maybe(gated(
            SidebarAction::TogglePinBot {
                id: bot.id,
                pinned: !bot.pinned,
            },
            modal_open,
        ));
        grid.mount(
            widget::row::with_children(vec![
                crate::interaction::tooltip(control, tip),
                pin_btn.into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::XXS)
            .width(Length::Fill),
        )
    } else {
        grid.mount(crate::interaction::tooltip(control, tip))
    };
    with_bot_context_menu(mounted, bot, modal_open, in_bot_mode)
}

/// Focus ID for the expanded Bots section heading.
pub fn bots_heading_focus_id() -> Id {
    stable_id("bots.heading")
}

/// Focus ID for the compact rail "More bots" control.
pub fn bots_more_focus_id() -> Id {
    stable_id("bots.more")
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
    let search_query = if searching {
        fold(nav.query.trim())
    } else {
        Box::from("")
    };

    let listed: Vec<&SidebarBot> = bots
        .iter()
        .filter(|bot| {
            if searching {
                bot_matches(bot, &search_query) && (!attention_mode || bot.needs_attention())
            } else if attention_mode {
                bot.needs_attention()
            } else {
                bot.pinned
            }
        })
        .collect();

    let unpinned_count = bots.iter().filter(|bot| !bot.pinned).count();
    let unpinned_attention = bots
        .iter()
        .filter(|bot| !bot.pinned && bot.needs_attention())
        .count();
    let total_attention = automation_attention.max(
        bots.iter()
            .filter(|bot| bot.warning.is_some() || bot.attention)
            .count(),
    );

    // When filtering by Attention or searching with no matching bots, don't
    // occupy empty space above Projects.
    if (attention_mode || searching) && listed.is_empty() {
        return None;
    }

    if compact {
        let mut cells: Vec<Element<'static, SidebarAction>> = Vec::with_capacity(listed.len() + 1);
        for bot in &listed {
            cells.push(bot_row(bot, "", true, modal_open, false));
        }
        if !attention_mode {
            let label = if total_attention > 0 {
                bots_heading_label(total_attention)
            } else if unpinned_count > 0 {
                format!("All bots ({unpinned_count} more)")
            } else {
                "Bots".to_owned()
            };
            let badges = if total_attention > 0 || unpinned_attention > 0 {
                rail::Badges {
                    news: Some(if unpinned_attention > 0 {
                        rail::News::Warning
                    } else {
                        rail::News::Unread
                    }),
                    activity: None,
                }
            } else {
                rail::Badges::default()
            };
            let grid = RowGrid::child(true);
            let more = grid
                .control(
                    grid.rail(Icon::More.handle().icon().size(rail::CHILD_GLYPH), badges),
                    false,
                )
                .id(bots_more_focus_id())
                .name(label.clone())
                .on_press_maybe(gated(SidebarAction::EnterBotMode, modal_open));
            cells.push(grid.mount(crate::interaction::tooltip(more, label)));
        }
        return Some(rail::group(
            widget::column::with_children(cells)
                .align_x(Alignment::Center)
                .width(Length::Fill)
                .into(),
            !listed.is_empty(),
        ));
    }

    let collapsed = nav.bots_collapsed && !attention_mode && !searching;
    let heading_name = bots_heading_label(total_attention);
    let mut heading_parts: Vec<Element<'static, SidebarAction>> =
        vec![design::heading("Bots").into()];
    if total_attention > 0 {
        heading_parts.push(crate::ui_controls::decorative(
            crate::ui_controls::count_badge(
                total_attention.to_string(),
                crate::ui_controls::CountTone::Warning,
            ),
        ));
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
    .class(row_button_style::<false, false, SIDEBAR_FILL>(false))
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
            gated(SidebarAction::NewBot, modal_open),
            stable_id("bots.new"),
        ));
        if !bots.is_empty() && !searching {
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
        if listed.len() > 6 {
            let rows = widget::column::with_children(
                listed
                    .into_iter()
                    .map(|bot| bot_row(bot, highlight_query, false, modal_open, false))
                    .collect::<Vec<_>>(),
            )
            .width(Length::Fill);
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
            for bot in listed {
                col = col.push(bot_row(bot, highlight_query, false, modal_open, false));
            }
        }
        if !attention_mode && !searching && !bots.is_empty() {
            let label_text = if unpinned_count > 0 {
                format!(
                    "{unpinned_count} more {}",
                    if unpinned_count == 1 { "bot" } else { "bots" }
                )
            } else {
                "All bots".to_owned()
            };
            let grid = RowGrid::child(false);
            let status: Option<Element<'static, SidebarAction>> =
                (unpinned_attention > 0).then(|| {
                    widget::icon(Icon::Warning.handle())
                        .size(design::ROW_ICON_SIZE)
                        .class(theme::Svg::custom(|theme| {
                            cosmic::iced::widget::svg::Style {
                                color: Some(design::warning_color(theme)),
                            }
                        }))
                        .into()
                });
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
                    status,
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
            let more = grid
                .control(content, false)
                .id(bots_more_focus_id())
                .name(format!("{label_text}, switch sidebar to Bots"))
                .on_press_maybe(gated(SidebarAction::EnterBotMode, modal_open));
            col = col.push(grid.mount(more));
        }
    }

    Some(col.into())
}

/// Header for the main sidebar when switched into Bot Mode.
pub(super) fn bot_mode_header<'a>(
    bots: &'a [SidebarBot],
    compact: bool,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    if compact {
        return window_gestures(
            widget::column::with_children(vec![
                icon_action(
                    Icon::ChevronLeft,
                    "Back to Projects",
                    gated(SidebarAction::ExitBotMode, modal_open),
                    stable_id("bots.back"),
                ),
                icon_action(
                    Icon::Plus,
                    "New bot",
                    gated(SidebarAction::NewBot, modal_open),
                    stable_id("bots.new"),
                ),
                icon_action(
                    Icon::History,
                    "Run history & commands",
                    gated(SidebarAction::OpenAutomations, modal_open),
                    stable_id("bots.manage"),
                ),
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
            crate::ui_controls::decorative(crate::ui_controls::count_badge(
                bots.len().to_string(),
                Default::default(),
            )),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
    )
    .class(row_button_style::<false, false, SIDEBAR_FILL>(false))
    .padding([2.0, space::XS])
    .name("Back to Projects")
    .id(stable_id("bots.back"))
    .on_press_maybe(gated(SidebarAction::ExitBotMode, modal_open));

    let row = widget::row::with_children(vec![
        crate::interaction::tooltip(back, "Back to Projects"),
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .into(),
        icon_action(
            Icon::Plus,
            "New bot",
            gated(SidebarAction::NewBot, modal_open),
            stable_id("bots.new"),
        ),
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
    state: &'a SidebarState,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let mut input = crate::ui_controls::field::search("Filter bots", &state.nav.bot_query)
        .padding([crate::ui_controls::field::INSET_Y, ROW_GUTTER])
        .width(Length::Fill);
    if !modal_open {
        input = input.on_input(SidebarAction::BotSearchChanged);
        let query = fold(state.nav.bot_query.trim());
        let first_action = bots
            .iter()
            .filter(|b| b.pinned && bot_matches(b, &query))
            .chain(bots.iter().filter(|b| !b.pinned && bot_matches(b, &query)))
            .next()
            .map(|bot| SidebarAction::OpenBot(bot.id))
            .or_else(|| {
                let existing_builtins: HashSet<&str> = bots
                    .iter()
                    .filter_map(|bot| bot.builtin_key.as_deref())
                    .collect();
                builtin::KEYS
                    .iter()
                    .copied()
                    .filter(|key| !existing_builtins.contains(*key))
                    .find(|key| {
                        query.is_empty()
                            || builtin::name(key)
                                .is_some_and(|name| search_score(&fold(name), &query).is_some())
                    })
                    .map(SidebarAction::AddBuiltinBot)
            });
        if let Some(action) = first_action {
            input = input.on_submit(move |_| action.clone());
        }
        if !state.nav.bot_query.is_empty() {
            input = input.trailing_icon(crate::ui_controls::field::clear(
                SidebarAction::BotSearchChanged(String::new()),
            ));
        }
    }
    input.id(bot_search_focus_id()).into()
}

/// Full scrollable bot list rendered in place of the Projects list when the
/// sidebar is in Bot Mode.
pub(super) fn bot_mode_list(
    bots: &[SidebarBot],
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let query: Box<str> = if compact {
        Box::from("")
    } else {
        fold(nav.bot_query.trim())
    };
    let matching: Vec<&SidebarBot> = bots.iter().filter(|bot| bot_matches(bot, &query)).collect();

    if compact {
        let cells: Vec<Element<'static, SidebarAction>> = matching
            .iter()
            .map(|bot| bot_row(bot, "", true, modal_open, true))
            .collect();
        let tray = rail::group(
            widget::column::with_children(cells)
                .align_x(Alignment::Center)
                .width(Length::Fill)
                .into(),
            !matching.is_empty(),
        );
        return widget::scrollable(
            widget::container(tray)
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

    let pinned: Vec<&SidebarBot> = matching.iter().copied().filter(|b| b.pinned).collect();
    let more: Vec<&SidebarBot> = matching.iter().copied().filter(|b| !b.pinned).collect();
    let existing_builtins: HashSet<&str> = bots
        .iter()
        .filter_map(|bot| bot.builtin_key.as_deref())
        .collect();
    let templates: Vec<&'static str> = builtin::KEYS
        .iter()
        .copied()
        .filter(|key| !existing_builtins.contains(*key))
        .filter(|key| {
            query.is_empty()
                || builtin::name(key)
                    .is_some_and(|name| search_score(&fold(name), &query).is_some())
        })
        .collect();

    let mut col = widget::column::with_capacity(pinned.len() + more.len() + templates.len() + 6)
        .spacing(space::XXS)
        .width(Length::Fill);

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

    if !pinned.is_empty() {
        col = col.push(group_heading("Pinned"));
        for bot in pinned {
            col = col.push(bot_row(bot, &nav.bot_query, false, modal_open, true));
        }
    }
    if !more.is_empty() {
        col = col.push(group_heading("More bots"));
        for bot in more {
            col = col.push(bot_row(bot, &nav.bot_query, false, modal_open, true));
        }
    }
    if !templates.is_empty() {
        col = col.push(group_heading("Built-in"));
        for &key in &templates {
            let name = builtin::name(key).unwrap_or(key);
            let desc = builtin::description(key).unwrap_or("");
            let grid = RowGrid::child(false);
            let label = search_label(
                name,
                &nav.bot_query,
                child_row_text_size(),
                RowInk::Idle.text_class(),
                TitleWeight::Row,
            );
            let content = grid.content(
                Icon::Plus.handle().icon().size(CHILD_ROW_ICON_SIZE),
                Some(label),
                None,
            );
            let control = grid
                .control(content, false)
                .id(entity_id("bot.builtin", key))
                .name(format!("Add {name}"))
                .on_press_maybe(gated(SidebarAction::AddBuiltinBot(key), modal_open));
            col = col.push(grid.mount(crate::interaction::tooltip(
                control,
                format!("{name} · {desc}"),
            )));
        }
    }
    if matching.is_empty() && templates.is_empty() {
        col = col.push(
            widget::container(
                design::caption(if query.is_empty() {
                    "No bots yet. Press + to add one."
                } else {
                    "No matching bots."
                })
                .class(theme::Text::Custom(design::muted_text)),
            )
            .padding(space::M),
        );
    }
    if query.is_empty() {
        let grid = RowGrid::child(false);
        let manage = grid
            .control(
                grid.content(
                    Icon::History
                        .handle()
                        .icon()
                        .size(CHILD_ROW_ICON_SIZE)
                        .class(theme::Svg::custom(|theme| {
                            cosmic::iced::widget::svg::Style {
                                color: Some(design::muted_icon_color(theme)),
                            }
                        })),
                    Some(
                        design::body("Run history & commands")
                            .class(theme::Text::Custom(design::muted_text))
                            .into(),
                    ),
                    None,
                ),
                false,
            )
            .id(stable_id("bots.manage"))
            .name("Open run history and commands")
            .on_press_maybe(gated(SidebarAction::OpenAutomations, modal_open));
        col = col.push(widget::container(grid.mount(manage)).padding(Padding {
            top: space::S,
            ..Padding::ZERO
        }));
    }

    crate::interaction::overflow_fade_y(
        widget::scrollable(
            widget::container(col)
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
