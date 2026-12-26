//! The compact navigation rail's cell: one glyph, centred, with its status as
//! badges pinned to the cell's corners.
//!
//! The rail used to reuse the expanded row's grid: a glyph slot followed by a
//! status slot, left-aligned in whatever width the rail left over. An unread
//! count stacked itself under its icon, a spinner sat beside the glyph and a
//! count wrapped onto a second line, so no two rows had the same silhouette.
//! Every rail row is now one fixed cell, and its status can only appear at one
//! of two fixed corners: news at the top right, activity, or a failure beside
//! more pressing news, at the bottom right.
//! Badges are drawn over the cell rather than laid out in it, so they never
//! move the glyph and never wrap. Each kind of news has its own shape as well
//! as its own colour, the shapes the expanded sidebar uses for the same
//! states, so waiting and failed stay apart where the theme's warning and
//! destructive colours are close, and for a reader who cannot tell them
//! apart by colour.

use cosmic::{
    Element,
    iced::{Alignment, Background, Border, Color, Length},
    theme,
    widget::{self, button},
};

use super::{AttentionState, AttentionSummary, COMPACT_WIDTH, Icon, SidebarAction};
use crate::design;

/// One rail cell: the rail less an equal gutter each side. The right gutter is
/// the scroll thumb's own rail; the matching left one puts the glyph column on
/// the rail's centre line rather than off to one side of it.
pub(super) const CELL_WIDTH: f32 = COMPACT_WIDTH - 2.0 * design::SCROLLBAR_GUTTER;
/// Every rail row is the same height, projects included, so the rail scrolls
/// in a steady rhythm.
pub(super) const CELL_HEIGHT: f32 = design::ROW_HEIGHT;
/// A project's identity: its avatar or initials.
pub(super) const PROJECT_CHIP: f32 = 22.0;
/// A channel, worktree or operation inside a project.
pub(super) const CHILD_GLYPH: u16 = design::ROW_ICON_SIZE;
/// A count's pill, ring included.
const PILL_HEIGHT: f32 = 14.0;
/// A badge is cut out of what it overlaps by a ring of the project tray it
/// sits on, so it reads as attached to the glyph rather than drawn on top of
/// it.
pub(super) const RING: f32 = 2.0;
/// Unread news, ring included.
pub(super) const DOT: f32 = 10.0;
/// A status glyph's backing disc, ring included: the warning triangle, the
/// error mark and the spinner.
pub(super) const DISC: f32 = 14.0;
const STATUS_GLYPH: u16 = 12;
const SPINNER: f32 = 10.0;

const _: () = assert!(PILL_HEIGHT <= DISC && DOT <= DISC);
const _: () = assert!(DISC <= CELL_HEIGHT / 2.0);

/// The top-right badge: the one piece of news most worth acting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum News {
    /// Unread updates: a dot. An expanded row says it with a bold title,
    /// which the rail does not draw.
    Unread,
    /// A problem with the row itself that needs the user: a deletion that
    /// failed, a project that cannot be reached. The expanded sidebar's
    /// warning triangle.
    Warning,
    /// An agent's state that needs the user: waiting on them, a failed
    /// update, a usage limit. Or, on a cell with nothing else to show, that
    /// something an agent left running goes on. The expanded sidebar's mark for the state.
    Agent(AttentionState),
    /// How many rows a folded section holds: a neutral pill, since counting
    /// them is not news the user has to act on.
    Count(usize),
}

/// What the bottom-right badge shows: whose work goes on, or a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Activity {
    /// An agent, in the expanded sidebar's working colour: the accent, since
    /// progress is not news the user has to act on.
    Agent,
    /// The application itself: a deletion, or a worktree being created.
    App,
    /// No work now, but an idle chat its provider will run again by itself:
    /// the expanded sidebar's muted loop mark.
    Scheduled,
    /// A failure, where an agent waiting for the user has the corner above.
    /// It outranks work going on beside it.
    Failed,
}

/// Everything a rail cell may pin to its glyph. Both corners are independent,
/// so an agent that is working in a channel with unread news shows both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Badges {
    pub news: Option<News>,
    pub activity: Option<Activity>,
}

impl Badges {
    /// The rail's reading of an attention summary. One badge has room for one
    /// thing, so it shows what most needs the user: an agent waiting on them,
    /// then a failed run, then unread news. Something failed beside an agent
    /// that waits takes the other corner. The tooltip and the
    /// accessible name still give the whole summary.
    pub fn attention(summary: AttentionSummary) -> Self {
        let news = match summary.state() {
            Some(AttentionState::Unread | AttentionState::Working) | None => {
                (summary.unread != 0).then_some(News::Unread)
            }
            Some(state) => Some(News::Agent(state)),
        };
        let failed = summary.failure().is_some()
            && !matches!(news, Some(News::Agent(AttentionState::Failed)));
        Self {
            news,
            activity: if failed {
                Some(Activity::Failed)
            } else {
                (summary.working != 0).then_some(Activity::Agent)
            },
        }
    }

    /// Marks a row whose idle chats the provider will run again by
    /// themselves. As on an expanded row, every attention state outranks
    /// it: it shows only on a cell with no other badge.
    pub fn scheduled(mut self, scheduled: bool) -> Self {
        if scheduled && self.activity.is_none() && self.news.is_none() {
            self.activity = Some(Activity::Scheduled);
        }
        self
    }

    /// How many things a tile leads to.
    pub fn count(count: usize) -> Self {
        Self {
            news: Some(News::Count(count)),
            activity: None,
        }
    }

    /// The Attention list's Working disclosure: how many agents are at
    /// work, and while it is folded, that the work goes on.
    pub fn in_progress(count: usize, collapsed: bool) -> Self {
        Self {
            news: Some(News::Count(count)),
            activity: collapsed.then_some(Activity::Agent),
        }
    }

    /// Work the application is doing to the row itself.
    pub fn busy() -> Self {
        Self {
            news: None,
            activity: Some(Activity::App),
        }
    }

    /// A problem with the row that needs the user.
    pub fn warning() -> Self {
        Self::default().warned(true)
    }

    /// Puts a problem with the row itself, if there is one, before any news
    /// its rows have. Work under way keeps its own corner.
    pub fn warned(mut self, problem: bool) -> Self {
        if problem {
            self.news = Some(News::Warning);
        }
        self
    }
}

/// The count as a pill can hold it: three characters at most.
pub(super) fn count_label(count: usize) -> String {
    if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    }
}

/// A rail cell's content: the glyph centred in its frame, with its badges.
pub(super) fn cell<'a>(
    glyph: impl Into<Element<'a, SidebarAction>>,
    badges: Badges,
) -> Element<'a, SidebarAction> {
    let mut layers: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(3);
    layers.push(
        widget::container(glyph)
            .class(design::transparent())
            .center_x(Length::Fixed(CELL_WIDTH))
            .center_y(Length::Fixed(CELL_HEIGHT))
            .into(),
    );
    if let Some(news) = badges.news {
        layers.push(
            widget::container(news_badge(news))
                .class(design::transparent())
                .align_x(Alignment::End)
                .align_y(Alignment::Start)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        );
    }
    if let Some(activity) = badges.activity {
        layers.push(
            widget::container(activity_badge(activity))
                .class(design::transparent())
                .align_x(Alignment::End)
                .align_y(Alignment::End)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        );
    }
    if layers.len() == 1 {
        layers.pop().expect("the glyph layer")
    } else {
        // The tile's name already says what its badges show.
        crate::ui_controls::decorative(
            cosmic::iced::widget::Stack::with_children(layers)
                .width(Length::Fixed(CELL_WIDTH))
                .height(Length::Fixed(CELL_HEIGHT)),
        )
    }
}

fn ring(theme: &cosmic::Theme) -> Color {
    design::rail_tray(theme)
}

fn news_badge<'a>(news: News) -> Element<'a, SidebarAction> {
    match news {
        News::Count(count) => count_pill(count, design::muted_icon_color, design::rail_tray),
        News::Unread => widget::container(cosmic::iced::widget::Space::new())
            .width(Length::Fixed(DOT))
            .height(Length::Fixed(DOT))
            .class(theme::Container::custom(|theme| widget::container::Style {
                background: Some(Background::Color(design::accent_color(theme))),
                border: Border {
                    color: ring(theme),
                    width: RING,
                    radius: (DOT / 2.0).into(),
                },
                ..Default::default()
            }))
            .into(),
        News::Warning => status_disc(
            widget::icon(Icon::Warning.handle())
                .size(STATUS_GLYPH)
                .into(),
            design::warning_color,
        ),
        // Its own box sets it off from the glyph, so it takes the whole disc.
        News::Agent(state) if state.waits_on_user() => super::attention_mark(state, DISC as u16),
        News::Agent(state) => status_disc(
            super::attention_mark(state, STATUS_GLYPH),
            state.look().tone.color(),
        ),
    }
}

fn count_pill<'a>(
    count: usize,
    fill: fn(&cosmic::Theme) -> Color,
    ink: fn(&cosmic::Theme) -> Color,
) -> Element<'a, SidebarAction> {
    // A single digit is a circle; longer counts grow the pill leftwards over
    // the glyph, never past the cell.
    crate::ui_controls::count_pill(
        count_label(count),
        crate::ui_controls::CountShape {
            height: PILL_HEIGHT,
            text_size: 9.5,
            font: design::heading_font(),
            inset: 1.5,
            ring: Some((RING, ring)),
        },
        move |theme| (fill(theme), Some(ink(theme))),
    )
}

/// A status glyph on a disc of the tray's colour, which cuts it out of the
/// glyph it overlaps.
fn status_disc<'a>(
    content: Element<'a, SidebarAction>,
    ink: fn(&cosmic::Theme) -> Color,
) -> Element<'a, SidebarAction> {
    widget::container(content)
        .center_x(Length::Fixed(DISC))
        .center_y(Length::Fixed(DISC))
        .class(theme::Container::custom(move |theme| {
            widget::container::Style {
                background: Some(Background::Color(ring(theme))),
                icon_color: Some(ink(theme)),
                border: Border {
                    radius: (DISC / 2.0).into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

fn activity_badge<'a>(activity: Activity) -> Element<'a, SidebarAction> {
    let ink: fn(&cosmic::Theme) -> Color = match activity {
        Activity::Agent => design::activity_color,
        Activity::App | Activity::Scheduled => design::muted_icon_color,
        Activity::Failed => AttentionState::Failed.look().tone.color(),
    };
    let mark = match activity {
        Activity::Scheduled => widget::icon(Icon::Repeat.handle())
            .size(STATUS_GLYPH)
            .into(),
        Activity::Failed => super::attention_mark(AttentionState::Failed, STATUS_GLYPH),
        Activity::Agent | Activity::App => crate::ui_controls::activity_spinner(SPINNER, ink),
    };
    status_disc(mark, ink)
}

/// A project's identity chip: its avatar, or its initials on its own colour.
pub(super) fn project_chip<'a, Message: 'a>(
    avatar: Option<&cosmic::iced::advanced::image::Handle>,
    initials: String,
    color: Color,
    muted: bool,
) -> Element<'a, Message> {
    let opacity = if muted { 0.5 } else { 1.0 };
    match avatar {
        Some(handle) => cosmic::iced::widget::image(handle.clone())
            .width(Length::Fixed(PROJECT_CHIP))
            .height(Length::Fixed(PROJECT_CHIP))
            .border_radius(design::RADIUS_S)
            .opacity(opacity)
            .into(),
        None => widget::container(
            widget::text(initials)
                .size(design::TEXT_CAPTION)
                .font(design::heading_font())
                .wrapping(cosmic::iced::widget::text::Wrapping::None),
        )
        .center_x(Length::Fixed(PROJECT_CHIP))
        .center_y(Length::Fixed(PROJECT_CHIP))
        .class(theme::Container::custom(move |_| {
            widget::container::Style {
                background: Some(Background::Color(color.scale_alpha(opacity))),
                // Identity colours are generated dark and saturated for white
                // initials in either theme; see `project_identity`.
                text_color: Some(Color::WHITE.scale_alpha(if muted { 0.7 } else { 1.0 })),
                border: Border {
                    radius: design::RADIUS_S.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into(),
    }
}

/// A project's rows in the rail, kept together on a shared tray when the
/// project shows any rows beneath its chip, so where one project ends and the
/// next begins is visible without labels.
pub(super) fn group<'a>(
    content: Element<'a, SidebarAction>,
    has_children: bool,
) -> Element<'a, SidebarAction> {
    let container = widget::container(content).width(Length::Fixed(CELL_WIDTH));
    if has_children {
        container
            .class(theme::Container::custom(|theme| widget::container::Style {
                background: Some(Background::Color(design::rail_tray(theme))),
                border: Border {
                    radius: design::RADIUS_M.into(),
                    ..Default::default()
                },
                ..Default::default()
            }))
            .into()
    } else {
        container.class(design::transparent()).into()
    }
}

/// A rail row's button: a rounded tile over the whole cell, so the pointer
/// target is the full cell, with a ring for keyboard focus: outside it, or
/// inside one that `pins` to the top of the rail, whose edge would cut it.
pub(super) fn control<'a>(
    content: Element<'a, SidebarAction>,
    selected: bool,
    pins: bool,
) -> button::Button<'a, SidebarAction> {
    button::custom(content)
        .class(match (selected, pins) {
            (true, true) => tile_style::<true, true>(),
            (true, false) => tile_style::<true, false>(),
            (false, true) => tile_style::<false, true>(),
            (false, false) => tile_style::<false, false>(),
        })
        .selected(selected)
        .current(selected)
        .padding(0)
        .width(Length::Fixed(CELL_WIDTH))
        .height(Length::Fixed(CELL_HEIGHT))
}

fn tile_style<const SELECTED: bool, const PINS: bool>() -> theme::Button {
    fn appearance(
        theme: &cosmic::Theme,
        focused: bool,
        selected: bool,
        pins: bool,
        lift: f32,
        disabled: bool,
    ) -> button::Style {
        let ink: Color = theme.current_container().on.into();
        let wash = if selected { 0.12 } else { 0.0 } + lift;
        let style = button::Style {
            background: (wash > 0.0).then(|| Background::Color(ink.scale_alpha(wash))),
            border_radius: theme.cosmic().corner_radii.radius_s.into(),
            icon_color: Some(if disabled { ink.scale_alpha(0.5) } else { ink }),
            text_color: Some(if disabled { ink.scale_alpha(0.5) } else { ink }),
            ..design::button_style()
        };
        if pins {
            crate::ui_controls::focus_ring_within(style, focused, theme)
        } else {
            crate::ui_controls::focus_ring(style, focused, theme)
        }
    }
    theme::Button::Custom {
        active: Box::new(|focused, theme| appearance(theme, focused, SELECTED, PINS, 0.0, false)),
        disabled: Box::new(|theme| appearance(theme, false, SELECTED, PINS, 0.0, true)),
        hovered: Box::new(|focused, theme| {
            let keyboard_fill = !SELECTED && focused && !crate::interaction::pointer_pressed_last();
            appearance(
                theme,
                focused,
                SELECTED,
                PINS,
                if keyboard_fill { 0.0 } else { 0.07 },
                false,
            )
        }),
        pressed: Box::new(|focused, theme| appearance(theme, focused, SELECTED, PINS, 0.1, false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `style` rings its tile outside or inside, while enabled.
    fn ring(style: &theme::Button) -> (bool, bool) {
        let theme::Button::Custom { active, .. } = style else {
            unreachable!();
        };
        let focused = active(true, &cosmic::Theme::dark());
        (focused.outline_width > 0.0, focused.border_width > 0.0)
    }

    #[test]
    fn a_tile_that_pins_is_ringed_inside_itself() {
        let dark = cosmic::Theme::dark();
        let hc = cosmic::Theme::dark_hc();
        let ring_in = |style: &theme::Button, theme: &cosmic::Theme| {
            let theme::Button::Custom { active, .. } = style else {
                unreachable!();
            };
            let focused = active(true, theme);
            (focused.outline_width > 0.0, focused.border_width > 0.0)
        };
        // Unselected tiles on normal themes use the soft neutral focus fill
        // with no edge; selected tiles and high contrast use a neutral edge
        // outside (normal) or inside (pinning).
        assert_eq!(ring(&tile_style::<false, false>()), (false, false));
        assert_eq!(ring(&tile_style::<false, true>()), (false, false));
        assert_eq!(ring_in(&tile_style::<true, false>(), &dark), (true, false));
        assert_eq!(ring_in(&tile_style::<true, true>(), &dark), (false, true));
        assert_eq!(ring_in(&tile_style::<false, false>(), &hc), (true, false));
        assert_eq!(ring_in(&tile_style::<false, true>(), &hc), (false, true));
    }

    #[test]
    fn counts_fit_a_three_character_pill() {
        assert_eq!(count_label(1), "1");
        assert_eq!(count_label(99), "99");
        assert_eq!(count_label(100), "99+");
    }

    #[test]
    fn badges_keep_news_and_activity_on_separate_corners() {
        let badges = Badges::attention(AttentionSummary {
            unread: 3,
            working: 1,
            failed: 0,
            waiting: 0,
            ..AttentionSummary::default()
        });
        assert_eq!(badges.news, Some(News::Unread));
        assert_eq!(badges.activity, Some(Activity::Agent));
    }

    /// Waiting and failed differ in shape, not only in a colour some themes
    /// and some readers barely tell apart; a waiting agent outranks a failed
    /// update, which outranks a usage limit, which outranks unread news: the
    /// order of the expanded sidebar's `AttentionSummary::state`.
    #[test]
    fn the_news_badge_shows_what_most_needs_the_user() {
        let waiting = Badges::attention(AttentionSummary {
            waiting: 1,
            failed: 1,
            unread: 4,
            ..AttentionSummary::default()
        });
        assert_eq!(waiting.news, Some(News::Agent(AttentionState::Waiting)));
        assert_eq!(waiting.activity, Some(Activity::Failed));
        let failed = Badges::attention(AttentionSummary {
            unread: 2,
            failed: 1,
            ..AttentionSummary::default()
        });
        assert_eq!(failed.news, Some(News::Agent(AttentionState::Failed)));
        assert_eq!(failed.activity, None, "one failure shows once");
        let limited = AttentionSummary {
            unread: 2,
            working: 1,
            ..AttentionSummary::default()
        }
        .limited(true);
        let limited = Badges::attention(limited);
        assert_eq!(limited.news, Some(News::Agent(AttentionState::Limited)));
        // A limited agent is not working, whatever it last reported.
        assert_eq!(limited.activity, None);
        assert_eq!(
            Badges::attention(AttentionSummary::default()),
            Badges::default()
        );
    }
}
