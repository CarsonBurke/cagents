//! The frame every page shares: one centred column, its title at the same
//! place in each, so going from one to another moves nothing but what is on
//! them.

use cosmic::{
    Element,
    iced::{Length, Padding},
    widget,
};

use crate::design::space;

/// The widest a page of text and settings grows, so a control stays near its
/// name.
pub const PAGE_WIDTH: f32 = 720.0;
/// The widest a page of columns grows, which a row is still read across.
pub const TABLE_PAGE_WIDTH: f32 = 960.0;
/// Below this a pane has little to spare for the room around its page.
pub const COMPACT_PAGE_WIDTH: f32 = 440.0;

/// The room at either side of a page in a pane `width` wide.
pub fn page_gutter(width: f32) -> f32 {
    if width < COMPACT_PAGE_WIDTH {
        space::M
    } else {
        space::XL
    }
}

/// The room above a page's title in a pane `width` wide.
pub fn page_top(width: f32) -> f32 {
    page_gutter(width)
}

/// Centres `content` in a pane `width` wide, no wider than `measure`, between
/// the gutters and clear of what is above and beneath it.
pub fn page_column<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    width: f32,
    measure: f32,
    top: f32,
    bottom: f32,
) -> widget::Container<'a, Message, cosmic::Theme> {
    let gutter = page_gutter(width);
    widget::container(
        widget::container(content)
            .width(Length::Fill)
            .max_width(measure),
    )
    .center_x(Length::Fill)
    .padding(Padding {
        top,
        right: gutter,
        bottom,
        left: gutter,
    })
}
