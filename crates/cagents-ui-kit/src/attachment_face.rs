//! What an attachment's [`tile`](crate::attachment_tile::tile) shows: a
//! picture, a chip standing in the text, and the × of each.
use crate::{design, ui_controls::Icon};
use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

/// How tall a picture above a message or under a bot's instructions is, and the
/// widest and narrowest it is drawn. One of other proportions is whole within
/// that.
pub const PICTURE_HEIGHT: f32 = 96.0;
pub const PICTURE_WIDTH: f32 = 240.0;
const PICTURE_LEAST_WIDTH: f32 = 48.0;
/// The × in a tile's corner.
pub const ATTACHMENT_CLOSE: f32 = 18.0;

/// An image as a picture, in its own proportions, or the
/// room for one with an image glyph until it is loaded.
pub fn picture_face<Message: 'static>(
    thumbnail: Option<&iced::widget::image::Handle>,
) -> Element<'static, Message> {
    let width = match thumbnail {
        Some(iced::widget::image::Handle::Rgba { width, height, .. }) if *height > 0 => {
            (PICTURE_HEIGHT * *width as f32 / *height as f32)
                .clamp(PICTURE_LEAST_WIDTH, PICTURE_WIDTH)
        }
        _ => PICTURE_HEIGHT,
    };
    let picture: Element<'static, Message> = match thumbnail {
        Some(handle) => iced::widget::image(handle.clone())
            .width(Length::Fill)
            .height(Length::Fill)
            .content_fit(iced::ContentFit::Contain)
            .border_radius([design::RADIUS_S - design::BORDER_WIDTH; 4])
            .into(),
        None => widget::container(crate::ui_controls::passive_icon(
            Icon::Image,
            design::COMPACT_ICON_SIZE,
        ))
        .center(Length::Fill)
        .into(),
    };
    widget::container(picture)
        .width(Length::Fixed(width))
        .height(Length::Fixed(PICTURE_HEIGHT))
        .padding(design::BORDER_WIDTH)
        .class(design::surface(
            Some(design::sunken),
            [design::RADIUS_S; 4],
            true,
        ))
        .into()
}

/// An image chip in the draft's text: as tall as fits a line of the
/// composer's text with a little air, so a line holding one is no taller
/// than any other.
const INLINE_CHIP_HEIGHT: f32 = 17.0;
/// Its thumbnail, a landscape crop of the image.
const INLINE_THUMBNAIL: (f32, f32) = (22.0, 13.0);
/// Its number's size, and the width each digit takes.
const INLINE_NUMBER_SIZE: f32 = 12.0;
const INLINE_DIGIT: f32 = 7.0;
/// Its ×, a square at its end.
const INLINE_CLOSE: f32 = 15.0;
/// The room at its start, between its thumbnail and number, and before
/// its ×.
const INLINE_INSET: f32 = 2.0;
const INLINE_GAP: f32 = 4.0;

/// How wide an image chip in the text is that shows `number`, with a × or
/// without one in a draft that is fixed.
pub fn inline_chip_width(number: usize, removable: bool) -> f32 {
    let digits = number.max(1).ilog10() as f32 + 1.0;
    let end = if removable {
        INLINE_GAP / 2.0 + INLINE_CLOSE + 1.0
    } else {
        INLINE_GAP
    };
    INLINE_INSET + INLINE_THUMBNAIL.0 + INLINE_GAP + digits * INLINE_DIGIT + end
}

/// An image chip's face in the text: its thumbnail and the number the
/// message gives it, with room at its end for the × the tile draws there.
pub fn inline_chip_face<Message: 'static>(
    thumbnail: Option<&iced::widget::image::Handle>,
    number: usize,
    removable: bool,
) -> Element<'static, Message> {
    let (width, height) = INLINE_THUMBNAIL;
    let picture: Element<'static, Message> = match thumbnail {
        Some(handle) => iced::widget::image(handle.clone())
            .width(Length::Fixed(width))
            .height(Length::Fixed(height))
            .content_fit(iced::ContentFit::Cover)
            .border_radius([3.0; 4])
            .into(),
        None => widget::container(crate::ui_controls::passive_icon(Icon::Image, 12))
            .width(Length::Fixed(width))
            .height(Length::Fixed(height))
            .center_x(Length::Fixed(width))
            .into(),
    };
    let digits = number.max(1).ilog10() as f32 + 1.0;
    let label = widget::text(number.to_string())
        .size(INLINE_NUMBER_SIZE)
        .line_height(iced::widget::text::LineHeight::Absolute(
            INLINE_CHIP_HEIGHT.into(),
        ))
        .wrapping(iced::widget::text::Wrapping::None)
        .width(Length::Fixed(digits * INLINE_DIGIT))
        .align_x(Alignment::Center);
    widget::container(
        widget::row::with_children(vec![picture, label.into()])
            .spacing(INLINE_GAP)
            .align_y(Alignment::Center),
    )
    .padding(iced::Padding::ZERO.left(INLINE_INSET))
    .width(Length::Fixed(inline_chip_width(number, removable)))
    .height(Length::Fixed(INLINE_CHIP_HEIGHT))
    .align_y(iced::alignment::Vertical::Center)
    .class(design::transparent())
    .into()
}

/// An image chip's ×, at its end. Bare until the pointer is on it, as the
/// chip around it is quiet.
pub fn inline_chip_close<'a, Message: Clone + 'static>(
    remove: Option<Message>,
) -> Element<'a, Message> {
    let Some(remove) = remove else {
        return widget::Space::new().width(0).height(0).into();
    };
    let style = |hovered: bool| {
        move |focused: bool, theme: &cosmic::Theme| {
            let component = &theme.current_container().component;
            let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
            crate::ui_controls::focus_ring(
                widget::button::Style {
                    background: (hovered && !keyboard_focused)
                        .then(|| iced::Background::Color(design::lift_pressed(theme))),
                    icon_color: Some(if hovered || keyboard_focused {
                        component.on.into()
                    } else {
                        design::muted_icon_color(theme)
                    }),
                    border_radius: 4.0.into(),
                    ..design::button_style()
                },
                focused,
                theme,
            )
        }
    };
    let control = widget::button::custom(
        widget::container(widget::icon(Icon::Close.handle()).size(10))
            .center(Length::Fixed(INLINE_CLOSE)),
    )
    .name("Remove image")
    .padding(0)
    .width(Length::Fixed(INLINE_CLOSE))
    .height(Length::Fixed(INLINE_CLOSE))
    .on_press(remove)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(style(false)),
        disabled: Box::new(move |theme| style(false)(false, theme)),
        hovered: Box::new(style(true)),
        pressed: Box::new(style(true)),
    });
    crate::interaction::tooltip_above(control, "Remove image")
}

/// The tray's small remove button, which sits inside its tile's corner. A
/// fixed draft's tile has none to show, rather than one that does nothing.
pub fn attachment_close<'a, Message: Clone + 'static>(
    remove: Option<Message>,
) -> Element<'a, Message> {
    let Some(remove) = remove else {
        return widget::Space::new()
            .width(Length::Fixed(ATTACHMENT_CLOSE))
            .height(Length::Fixed(ATTACHMENT_CLOSE))
            .into();
    };
    let style = |hovered: bool| {
        move |focused: bool, theme: &cosmic::Theme| {
            crate::ui_controls::focus_ring(
                widget::button::Style {
                    background: Some(iced::Background::Color(iced::Color {
                        a: if hovered { 0.9 } else { 0.7 },
                        ..iced::Color::BLACK
                    })),
                    border_radius: (ATTACHMENT_CLOSE / 2.0).into(),
                    ..design::button_style()
                },
                focused,
                theme,
            )
        }
    };
    let control = widget::button::custom(
        widget::container(
            widget::icon(Icon::Close.handle())
                .size(10)
                // White on its dark disc in every theme. The container would
                // give the × the theme's own color over the button's.
                .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|_| {
                    iced::widget::svg::Style {
                        color: Some(iced::Color::WHITE),
                    }
                }))),
        )
        .center(Length::Fixed(ATTACHMENT_CLOSE)),
    )
    .name("Remove attachment")
    .padding(0)
    .width(Length::Fixed(ATTACHMENT_CLOSE))
    .height(Length::Fixed(ATTACHMENT_CLOSE))
    .on_press(remove)
    .class(cosmic::theme::Button::Custom {
        active: Box::new(style(false)),
        disabled: Box::new(move |theme| style(false)(false, theme)),
        hovered: Box::new(style(true)),
        pressed: Box::new(style(true)),
    });
    crate::interaction::tooltip_above(control, "Remove attachment")
}
