//! Small read-only pieces of a row or a card: status pills, change counts,
//! and the frame around a review comment.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length},
    widget,
};

use crate::design::{self, Tone, caption, heading, space};

/// A small status pill.
///
/// A condition with a name -- open, merged, failing, resolved -- is not another
/// sentence at the same weight as the column around it. Giving it a shape and a
/// tone lets the eye find the state before it reads any of the words, which is
/// the whole reason the state is on the row.
pub fn badge<'a, Message: 'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    tone: Tone,
) -> Element<'a, Message> {
    badge_with_width(label.into(), tone, None)
}

/// A status pill constrained to its table cell. The caller supplies the full
/// label through a tooltip or accessible name when the caption is shortened.
pub fn bounded_badge<'a, Message: 'a>(
    label: impl Into<Cow<'a, str>> + 'a,
    tone: Tone,
    width: f32,
) -> Element<'a, Message> {
    badge_with_width(label.into(), tone, Some(width.max(0.0)))
}

fn badge_with_width<'a, Message: 'a>(
    label: Cow<'a, str>,
    tone: Tone,
    width: Option<f32>,
) -> Element<'a, Message> {
    // In the pill's own colour; one that is held to its cell fades there.
    let text: Element<'a, Message> = if width.is_some() {
        crate::ui_controls::FadeText::caption(label)
            .class(cosmic::theme::Text::Default)
            .into()
    } else {
        caption(label)
            .wrapping(iced::widget::text::Wrapping::None)
            .class(cosmic::theme::Text::Default)
            .into()
    };
    let pill = widget::container(text)
        .padding(iced::Padding {
            top: 1.0,
            right: space::XS + space::XXS,
            bottom: 1.0,
            left: space::XS + space::XXS,
        })
        .class(cosmic::theme::Container::custom(move |theme| {
            let color = tone.resolve(theme);
            let mut wash = color;
            // Strong enough to read as a filled pill, weak enough that the label
            // on top keeps its tone; where the tone alone would not read on the
            // pill, the label leans toward the ink as far as it needs to.
            wash.a *= 0.18;
            widget::container::Style {
                background: Some(iced::Background::Color(wash)),
                text_color: Some(design::tone_text_color_on_wash(theme, color, wash.a)),
                border: iced::Border {
                    radius: design::RADIUS_XS.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }));
    match width {
        Some(width) => pill.max_width(width).clip(true).into(),
        None => pill.into(),
    }
}

/// What a [`count_badge`]'s count says about its section, and so its tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CountTone {
    /// How many there are, and nothing more.
    #[default]
    Neutral,
    /// Some of them want looking at, such as warnings.
    Warning,
    /// Some of them are failures, such as errors.
    Danger,
    /// On an accent-filled control, such as a primary button, whose fill it
    /// shades rather than adding a hue of its own.
    OnAccent,
    /// News the user has not read yet, such as a sidebar row's unread
    /// conversations: filled with the accent, the one count loud enough to
    /// find in a column of names. The projects rail's unread pill wears the
    /// same fill and ink.
    Accent,
    /// Inside an active filter tab or selected chip (`All 11`), where a soft
    /// accent wash keeps the pill crisp on top of an elevated thumb instead
    /// of grey-on-grey mud.
    Selected,
}

/// The ink of a count or figure drawn on the theme's accent fill.
pub fn on_accent_color(theme: &Theme) -> iced::Color {
    theme.cosmic().accent.on.into()
}

/// The height of a [`count_badge`], and the width of a one-figure one.
pub const COUNT_BADGE_HEIGHT: f32 = 16.0;
/// A [`count_badge`]'s inset either side of its figures.
const COUNT_BADGE_PADDING: f32 = 5.0;
/// The widest a figure or `+` is drawn in a [`count_badge`] in the usual
/// interface fonts, with room to spare: their bold figures are 0.55 to 0.7 em
/// at its 10.5 px.
const COUNT_BADGE_FIGURE_WIDTH: f32 = 7.5;

/// About the most room a [`count_badge`] showing `count` takes, for a layout
/// that must clear the badge before it is drawn, such as a hover-revealed
/// control laid over it. An estimate from the usual interface fonts: an
/// unusually wide one may draw a little past it.
pub fn count_badge_width_bound(count: &str) -> f32 {
    match count.chars().count() {
        0 | 1 => COUNT_BADGE_HEIGHT,
        figures => 2.0 * COUNT_BADGE_PADDING + figures as f32 * COUNT_BADGE_FIGURE_WIDTH,
    }
}

/// How many items a section, tab or list holds, as a small rounded badge
/// beside its name.
///
/// A bare number after a heading reads as part of the heading, or as stray
/// text; a filled pill reads at once as a count. Counts beside a name use
/// this one shape, so a reader learns it once; the projects rail's overlaid
/// counts are the same [`count_pill`], smaller and ringed. Callers say the
/// count in the accessible name of the control it labels.
///
/// Leave the badge out at zero when the body beneath already says it is
/// empty, as an empty Work board lane does; show "0" when the zero is the
/// news, as for a search that found nothing.
///
/// A single figure is a circle, whatever its glyph's width, so a column of
/// one-digit counts lines up; longer counts grow into a pill.
pub fn count_badge<'a, Message: 'a>(
    count: impl Into<Cow<'a, str>> + 'a,
    tone: CountTone,
) -> Element<'a, Message> {
    count_pill(
        count,
        CountShape {
            height: COUNT_BADGE_HEIGHT,
            text_size: design::TEXT_CAPTION - 0.5,
            font: cosmic::font::semibold(),
            inset: COUNT_BADGE_PADDING,
            ring: None,
        },
        move |theme| count_badge_paint(theme, tone),
    )
}

/// A breathable count pill for filter tabs and segmented strips (`All 11`,
/// `Claude Code 7`). Uses 18px height, balanced horizontal padding, and upgrades
/// to [`CountTone::Selected`] on the active segment so active vs. inactive
/// hierarchy stays razor-sharp in both dark and light themes.
pub fn filter_count_badge<'a, Message: 'a>(
    count: impl Into<Cow<'a, str>> + 'a,
    selected: bool,
) -> Element<'a, Message> {
    let tone = if selected {
        CountTone::Selected
    } else {
        CountTone::Neutral
    };
    count_pill(
        count,
        CountShape {
            height: 18.0,
            text_size: design::TEXT_CAPTION,
            font: cosmic::font::semibold(),
            inset: 5.5,
            ring: None,
        },
        move |theme| count_badge_paint(theme, tone),
    )
}

/// The geometry of a [`count_pill`].
#[derive(Debug, Clone, Copy)]
pub struct CountShape {
    /// The pill's height, ring included, and the width of a one-figure one.
    pub height: f32,
    pub text_size: f32,
    pub font: iced::Font,
    /// The room either side of two or more figures.
    pub inset: f32,
    /// A border of a surface's colour, `(width, colour)`, which cuts a pill
    /// laid over a glyph out of it.
    pub ring: Option<(f32, fn(&Theme) -> iced::Color)>,
}

/// A count in a rounded pill of `shape`, filled and inked by `paint`: the one
/// shape behind [`count_badge`] and the projects rail's overlaid counts, so
/// both draw a single figure as a circle and grow into a pill alike.
pub fn count_pill<'a, Message: 'a>(
    count: impl Into<Cow<'a, str>> + 'a,
    shape: CountShape,
    paint: impl Fn(&Theme) -> (iced::Color, Option<iced::Color>) + 'a,
) -> Element<'a, Message> {
    let count = count.into();
    // A circle has no room for an inset: its figure is centred, whatever the
    // font's figure width.
    let (width, inset) = if count.chars().count() <= 1 {
        (Length::Fixed(shape.height), 0.0)
    } else {
        (Length::Shrink, shape.inset)
    };
    let ring_width = shape.ring.map_or(0.0, |(width, _)| width);
    widget::container(
        widget::text(count)
            .size(shape.text_size)
            .line_height(iced::widget::text::LineHeight::Absolute(
                (shape.height - 2.0 * ring_width).into(),
            ))
            .font(shape.font)
            .wrapping(iced::widget::text::Wrapping::None),
    )
    .padding([0.0, ring_width + inset])
    .center_y(Length::Fixed(shape.height))
    .align_x(Alignment::Center)
    .width(width)
    .class(cosmic::theme::Container::custom(move |theme| {
        let (fill, ink) = paint(theme);
        widget::container::Style {
            background: Some(iced::Background::Color(fill)),
            text_color: ink,
            border: iced::Border {
                color: shape
                    .ring
                    .map_or(iced::Color::TRANSPARENT, |(_, ring)| ring(theme)),
                width: ring_width,
                radius: (shape.height / 2.0).into(),
            },
            ..Default::default()
        }
    }))
    .into()
}

fn count_badge_paint(theme: &Theme, tone: CountTone) -> (iced::Color, Option<iced::Color>) {
    let wash = |mut color: iced::Color, strength: f32| {
        color.a *= strength;
        color
    };
    let on: iced::Color = theme.current_container().on.into();
    match tone {
        // A wash of the text colour, so the pill sits on any surface it is
        // drawn over, hovered and selected rows included, at either polarity.
        // Its figure is no louder than the muted name beside it.
        CountTone::Neutral => (wash(on, 0.12), Some(design::muted_color(theme))),
        // A light wash keeps the tone's ink readable on grey surfaces too.
        CountTone::Warning => {
            let color = design::warning_color(theme);
            (
                wash(color, 0.12),
                Some(design::tone_text_color_on_wash(theme, color, 0.12)),
            )
        }
        CountTone::Danger => {
            let color = design::destructive_color(theme);
            (wash(color, 0.12), Some(color))
        }
        // The control's own label colour carries through.
        CountTone::OnAccent => (iced::Color::from_rgba(0.0, 0.0, 0.0, 0.2), None),
        CountTone::Accent => (design::accent_color(theme), Some(on_accent_color(theme))),
        CountTone::Selected => (
            design::selected_badge_fill(theme),
            Some(design::selected_badge_text(theme)),
        ),
    }
}

/// A `+12 −4` change count, with each side carrying its own semantic tone.
///
/// [`crate::repository::line_change_counts`] joins the two sides with a single
/// space and omits a side it measured as zero, so the position of that space
/// is all that is needed to tell the added part from the removed part. The
/// counts are the only place the shell states a magnitude of change, and a
/// monochrome `+141 −3` makes the reader parse the sign to learn which
/// direction it went.
pub fn change_counts<'a, Message: 'a>(counts: &str) -> Element<'a, Message> {
    let tinted = |text: &str, style: fn(&Theme) -> iced::widget::text::Style| {
        caption(text.to_owned())
            .wrapping(iced::widget::text::Wrapping::None)
            .class(cosmic::theme::Text::Custom(style))
    };
    match counts.split_once(' ') {
        Some((added, removed)) => widget::row::with_children(vec![
            tinted(added, design::added_text).into(),
            tinted(removed, design::removed_text).into(),
        ])
        .spacing(space::XS)
        .align_y(iced::Alignment::Center)
        .into(),
        None => tinted(
            counts,
            if counts.starts_with('+') {
                design::added_text
            } else {
                design::removed_text
            },
        )
        .into(),
    }
}

/// The least a [`comment_card`]'s author keeps of its line, less for a shorter
/// name. What is beside it goes beneath it before that.
const MIN_AUTHOR_WIDTH: f32 = 200.0;

pub fn comment_card<'a, Message: 'a>(
    author: &str,
    created_at: &str,
    body: Element<'a, Message>,
    actions: Element<'a, Message>,
) -> Element<'a, Message> {
    let initial = author
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into());
    let time: Element<'a, Message> = match created_at.parse::<jiff::Timestamp>() {
        Ok(at) => time_caption(&crate::ui_controls::Calendar::now(), at),
        Err(_) => caption(created_at.to_owned()).into(),
    };
    widget::container(
        widget::column::with_children(vec![
            crate::ui_controls::labeled_controls(
                widget::row::with_children(vec![
                    widget::container(heading(initial))
                        .center_x(24)
                        .center_y(24)
                        .class(design::surface(
                            Some(design::raised),
                            [design::RADIUS_M; 4],
                            false,
                        ))
                        .into(),
                    heading(author.to_owned()).into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
                [time, actions],
            )
            .min_label(MIN_AUTHOR_WIDTH)
            .spacing(space::S)
            .label_gap(space::S)
            .into(),
            body,
        ])
        .spacing(space::S)
        .width(Length::Fill),
    )
    .padding(space::S)
    .width(Length::Fill)
    .class(design::surface(
        Some(design::raised),
        [design::RADIUS_S; 4],
        true,
    ))
    .into()
}

/// Something that happened, on one line of a timeline beside its
/// [`comment_card`]s: `parts` say what, and wrap; its age stays at the end.
pub fn timeline_note<'a, Message: 'a>(
    icon: crate::ui_controls::Icon,
    parts: Vec<Element<'a, Message>>,
    at: Option<jiff::Timestamp>,
    calendar: &crate::ui_controls::Calendar,
) -> Element<'a, Message> {
    widget::row::with_capacity(3)
        .push(
            widget::container(widget::icon(icon.handle()).size(design::COMPACT_ICON_SIZE + 2))
                .center_x(Length::Fixed(24.0)),
        )
        .push(
            widget::container(
                widget::row::with_children(parts)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .wrap(),
            )
            .width(Length::Fill),
        )
        .push_maybe(at.map(|at| time_caption(calendar, at)))
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
}

/// When something happened, as [`Calendar::recent`] reads it now, with the
/// full time on hover: `5 min ago`, `Yesterday at 23:42`.
///
/// [`Calendar::recent`]: crate::ui_controls::Calendar::recent
pub fn time_caption<'a, Message: 'a>(
    calendar: &crate::ui_controls::Calendar,
    at: jiff::Timestamp,
) -> Element<'a, Message> {
    crate::interaction::tooltip(
        caption(calendar.recent(at).text).wrapping(iced::widget::text::Wrapping::None),
        calendar.full(at),
    )
}

/// The home folder `~` names in this window: the device's, as it reported
/// it, in a window working on another device, and otherwise this computer's.
///
/// `None` while it is unknown. A device window never falls back to this
/// computer's home, which names a folder on another machine.
pub fn home_folder() -> Option<&'static Path> {
    if crate::device::is_remote() {
        crate::device::home().map(PathBuf::as_path)
    } else {
        cagents::chat::step_title::local_home()
    }
}

/// A path as a person would write it, with the home directory as `~`.
///
/// Every path this application shows lives under the user's home, so the
/// absolute prefix is noise that costs the readable tail its space when the
/// label has to fade. The home is [`home_folder`], so a device window
/// abbreviates with the device's home.
pub fn display_path(path: &Path) -> Cow<'_, str> {
    path_from_home(path, home_folder())
}

pub use cagents::chat::step_title::path_from_home;

/// `message` with a capital first letter and a closing full stop.
pub fn sentence(message: &str) -> String {
    let mut characters = message.chars();
    let mut sentence: String = characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default();
    if !sentence.ends_with('.') {
        sentence.push('.');
    }
    sentence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_abbreviated_only_with_the_home_it_is_given() {
        let device = Path::new("/home/device-user");
        assert_eq!(
            path_from_home(Path::new("/home/device-user/src/app/main.rs"), Some(device)),
            "~/src/app/main.rs"
        );
        // The home itself, a sibling sharing its name as a prefix, and a path
        // outside it keep their absolute form.
        assert_eq!(path_from_home(device, Some(device)), "/home/device-user");
        assert_eq!(
            path_from_home(Path::new("/home/device-user2/a"), Some(device)),
            "/home/device-user2/a"
        );
        assert_eq!(
            path_from_home(Path::new("/home/desktop-user/a"), Some(device)),
            "/home/desktop-user/a"
        );
        // While the device's home is unknown nothing is abbreviated, rather
        // than with this computer's home.
        assert_eq!(
            path_from_home(Path::new("/home/device-user/a"), None),
            "/home/device-user/a"
        );
    }
}
