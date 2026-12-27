//! Shared segmented controls and segmented filter tab bars.
//!
//! A segmented control seats its options inside a recessed track
//! ([`design::segment_well_fill`]) with a crisp hairline edge and lifts the
//! active choice onto an opaque elevated thumb ([`design::segment_thumb_fill`])
//! with a 1px highlight border and full-strength medium ink. Unselected peers
//! stay quieter until hovered, and count pills upgrade to an accent wash on
//! the active segment so active vs. inactive hierarchy is immediate in both
//! dark and light themes.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use crate::{
    design::{self, space},
    interaction::tooltip,
};

/// One item in a [`segmented_tabs`] bar or [`segmented_strip`].
pub struct Segment<'a, Message> {
    pub label: Cow<'a, str>,
    /// Optional count pill beside the label (e.g. provider account counts).
    pub count: Option<Cow<'a, str>>,
    /// Accessible name when different from `label`.
    pub name: Option<Cow<'a, str>>,
    /// Optional hover tooltip text.
    pub tooltip: Option<Cow<'a, str>>,
    /// Accessible description. A selected segment is announced as
    /// `"Selected"` ahead of it, so it need not say so.
    pub description: Option<Cow<'a, str>>,
    pub selected: bool,
    pub id: Option<widget::Id>,
    pub on_press: Option<Message>,
}

impl<'a, Message> Segment<'a, Message> {
    pub fn new(label: impl Into<Cow<'a, str>>, selected: bool) -> Self {
        Self {
            label: label.into(),
            count: None,
            name: None,
            tooltip: None,
            description: None,
            selected,
            id: None,
            on_press: None,
        }
    }

    pub fn count(mut self, count: impl Into<Cow<'a, str>>) -> Self {
        self.count = Some(count.into());
        self
    }

    pub fn count_maybe(mut self, count: Option<Cow<'a, str>>) -> Self {
        self.count = count;
        self
    }

    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn tooltip(mut self, tip: impl Into<Cow<'a, str>>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn tooltip_maybe(mut self, tip: Option<Cow<'a, str>>) -> Self {
        self.tooltip = tip;
        self
    }

    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }

    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }
}

/// The visual height of an intrinsic filter-tab segment (`All 11`, `Claude Code 7`).
const TAB_SEGMENT_HEIGHT: f32 = 26.0;
/// The visual height of a compact full-width popover segment (`Reasoning effort`,
/// `Mode | Rules | Auto context`).
const COMPACT_SEGMENT_HEIGHT: f32 = 24.0;
/// Track padding around filter tabs (concentric outer radius = `RADIUS_S + 3.0`).
const TAB_TRACK_INSET: f32 = 3.0;
/// Track padding around compact controls (concentric outer radius = `RADIUS_S + 2.0`).
const COMPACT_TRACK_INSET: f32 = space::XXS;

/// Shared container style for a recessed segmented control track.
pub fn segmented_track_style(inset: f32) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| widget::container::Style {
        background: Some(iced::Background::Color(design::segment_well_fill(theme))),
        border: iced::Border {
            color: design::segment_well_border(theme),
            width: design::BORDER_WIDTH,
            radius: (design::RADIUS_S + inset).into(),
        },
        ..Default::default()
    })
}

/// Shared button style for a segment inside a recessed segmented track.
///
/// The active segment sits on an elevated opaque thumb with a 1px highlight
/// edge and full-strength ink; inactive segments use quieter secondary ink and
/// lift gently on hover.
pub fn segment_button_style(selected: bool) -> cosmic::theme::Button {
    let appearance = move |focused: bool, hovered: bool, pressed: bool, theme: &cosmic::Theme| {
        let on: iced::Color = theme.current_container().on.into();
        let (background, border_width, border_color, text_color) = if selected {
            (
                Some(iced::Background::Color(design::segment_thumb_fill(theme))),
                design::BORDER_WIDTH,
                design::segment_thumb_border(theme),
                on,
            )
        } else if pressed {
            (
                Some(iced::Background::Color(super::pressed_fill(theme))),
                0.0,
                iced::Color::TRANSPARENT,
                on,
            )
        } else if focused && !crate::interaction::pointer_pressed_last() {
            (None, 0.0, iced::Color::TRANSPARENT, on)
        } else if hovered {
            (
                Some(iced::Background::Color(design::option_hover_fill(theme))),
                0.0,
                iced::Color::TRANSPARENT,
                on,
            )
        } else {
            (
                None,
                0.0,
                iced::Color::TRANSPARENT,
                design::muted_icon_color(theme),
            )
        };
        super::focus_ring(
            widget::button::Style {
                background,
                border_radius: design::RADIUS_S.into(),
                border_width,
                border_color,
                text_color: Some(text_color),
                icon_color: Some(text_color),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, false, false, theme)),
        disabled: Box::new(move |theme| {
            let mut style = appearance(false, false, false, theme);
            style.text_color = Some(design::disabled_color(theme));
            style.icon_color = Some(design::disabled_color(theme));
            style
        }),
        hovered: Box::new(move |focused, theme| appearance(focused, true, false, theme)),
        pressed: Box::new(move |focused, theme| appearance(focused, true, true, theme)),
    }
}

/// An intrinsic-width segmented filter/tab strip (for example, provider filter
/// tabs with count pills such as `All 11 | Claude Code 7 | Codex 2`).
pub fn segmented_tabs<'a, Message: Clone + 'a>(
    segments: Vec<Segment<'a, Message>>,
) -> Element<'a, Message> {
    let items: Vec<Element<'a, Message>> = segments
        .into_iter()
        .map(|segment| build_segment(segment, false, false, false, TAB_SEGMENT_HEIGHT))
        .collect();
    widget::container(
        widget::row::with_children(items)
            .spacing(space::XXS)
            .align_y(Alignment::Center),
    )
    .padding(TAB_TRACK_INSET)
    .class(segmented_track_style(TAB_TRACK_INSET))
    .into()
}

/// A compact intrinsic-width segmented bar (for example, chart range `1W | 1M | 3M`
/// or permission rule behavior `Allow | Ask | Deny`).
pub fn segmented_compact<'a, Message: Clone + 'a>(
    segments: Vec<Segment<'a, Message>>,
) -> Element<'a, Message> {
    let items: Vec<Element<'a, Message>> = segments
        .into_iter()
        .map(|segment| build_segment(segment, true, false, false, COMPACT_SEGMENT_HEIGHT))
        .collect();
    widget::container(
        widget::row::with_children(items)
            .spacing(space::XXS)
            .align_y(Alignment::Center),
    )
    .padding(COMPACT_TRACK_INSET)
    .class(segmented_track_style(COMPACT_TRACK_INSET))
    .into()
}

/// A full-width segmented selector spanning its container (for example,
/// popover page tabs `Mode | Rules | Auto context` or `Reasoning effort`
/// levels). Uses proportional fill portions so longer labels (`Default`,
/// `Auto context`) keep breathable horizontal padding alongside short ones
/// (`Low`, `Max`).
pub fn segmented_full_width<'a, Message: Clone + 'a>(
    segments: Vec<Segment<'a, Message>>,
    compact_text: bool,
) -> Element<'a, Message> {
    let proportional = segments.len() > 4;
    let items: Vec<Element<'a, Message>> = segments
        .into_iter()
        .map(|segment| {
            build_segment(
                segment,
                compact_text,
                true,
                proportional,
                COMPACT_SEGMENT_HEIGHT,
            )
        })
        .collect();
    widget::container(
        widget::row::with_children(items)
            .spacing(space::XXS)
            .align_y(Alignment::Center)
            .width(Length::Fill),
    )
    .padding(COMPACT_TRACK_INSET)
    .width(Length::Fill)
    .class(segmented_track_style(COMPACT_TRACK_INSET))
    .into()
}

fn build_segment<'a, Message: Clone + 'a>(
    segment: Segment<'a, Message>,
    compact_text: bool,
    fill_width: bool,
    proportional: bool,
    height: f32,
) -> Element<'a, Message> {
    let Segment {
        label,
        count,
        name,
        tooltip: tip,
        description,
        selected,
        id,
        on_press,
    } = segment;

    let label_chars = label.chars().count();
    let text_widget = if compact_text {
        widget::text(label.clone())
            .size(11.5)
            .line_height(iced::widget::text::LineHeight::Absolute(16.0.into()))
            .font(if selected {
                design::heading_font()
            } else {
                cosmic::font::default()
            })
            .wrapping(iced::widget::text::Wrapping::None)
    } else if selected {
        design::heading(label.clone()).wrapping(iced::widget::text::Wrapping::None)
    } else {
        design::body(label.clone()).wrapping(iced::widget::text::Wrapping::None)
    };

    let accessible_name: Cow<'a, str> = match (name, &count) {
        (Some(name), _) => name,
        (None, Some(count)) => Cow::Owned(format!("{label}, {count}")),
        (None, None) => label.clone(),
    };
    let accessible_description: Option<Cow<'a, str>> = match description {
        Some(description) if selected => Some(Cow::Owned(format!("Selected. {description}"))),
        None if selected => Some(Cow::Borrowed("Selected")),
        description => description,
    };

    let inner: Element<'a, Message> = if let Some(count) = count {
        widget::row::with_children(vec![
            text_widget.into(),
            super::filter_count_badge(count, selected),
        ])
        .spacing(space::XS + space::XXS)
        .align_y(Alignment::Center)
        .into()
    } else {
        text_widget.into()
    };

    let width = if fill_width {
        if proportional {
            let weight = (label_chars.max(3) + 3).min(u16::MAX as usize) as u16;
            Length::FillPortion(weight)
        } else {
            Length::Fill
        }
    } else {
        Length::Shrink
    };

    let horizontal_pad = if fill_width {
        space::XS
    } else if compact_text {
        space::S
    } else {
        space::S + space::XXS
    };

    let content = widget::container(inner)
        .class(design::transparent())
        .center_x(if fill_width {
            Length::Fill
        } else {
            Length::Shrink
        })
        .center_y(Length::Fill);

    let mut button = widget::button::custom(content)
        .name(accessible_name)
        .selected(selected)
        .class(segment_button_style(selected))
        .padding([0.0, horizontal_pad])
        .width(width)
        .height(Length::Fixed(height))
        .on_press_maybe(on_press);

    if let Some(id) = id {
        button = button.id(id);
    }
    if let Some(desc) = accessible_description {
        button = button.description(desc);
    }
    match tip {
        Some(tip) => tooltip(button, tip),
        None => button.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_segment_thumb_stands_clearly_above_recessed_track() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let cosmic::theme::Button::Custom {
                active: sel_active, ..
            } = segment_button_style(true)
            else {
                panic!("custom style");
            };
            let cosmic::theme::Button::Custom {
                active: rest_active,
                hovered: rest_hover,
                ..
            } = segment_button_style(false)
            else {
                panic!("custom style");
            };
            let selected = sel_active(false, &theme);
            let inactive = rest_active(false, &theme);
            let hovered = rest_hover(false, &theme);
            assert!(selected.background.is_some());
            assert!(
                selected.border_width > 0.0,
                "active thumb has crisp 1px edge"
            );
            assert!(inactive.background.is_none());
            assert_ne!(selected.text_color, inactive.text_color);
            assert_eq!(hovered.text_color, selected.text_color);
            assert!(hovered.background.is_some());
        }
    }

    #[test]
    fn a_selected_segment_says_so_with_or_without_a_description() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        use iced_accessibility::accesskit::Role;

        let segment = |label: &'static str, selected: bool| {
            Segment::<'static, ()>::new(label, selected).on_press(())
        };
        let mut element = segmented_full_width(
            vec![
                segment("Mode", true).description("Permissions"),
                segment("Rules", false).description("Tool rules"),
                segment("Low", true),
                segment("High", false),
            ],
            false,
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(600.0, 80.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let description = |label: &str| {
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .map(|node| node.node())
                .find(|node| node.role() == Role::Button && node.label() == Some(label))
                .unwrap_or_else(|| panic!("no segment named {label}"))
                .description()
        };
        assert_eq!(description("Mode"), Some("Selected. Permissions"));
        assert_eq!(description("Rules"), Some("Tool rules"));
        assert_eq!(description("Low"), Some("Selected"));
        assert_eq!(description("High"), None);
    }
}
