//! A glyph in the list grid's icon column, with what it leads on the label
//! column: for lines that are not a [`list_row`](super::list_row) of their
//! own, such as a popover's header, a status line or a notice.
//!
//! Leading glyphs come in several sizes: a 12px state mark, a 14px identity,
//! a 16px row icon, a spinner. When each line set its glyph at its own width
//! and followed it with its own gap, the text after a 12px mark started 4px
//! before the text after a 16px icon, a line without a glyph started its
//! text where the others started their glyphs, and a caption beneath a line
//! started under the glyph rather than the words. Here every glyph is centred
//! in one column [`list::ICON`] wide and the text follows at [`list::GAP`],
//! so the centres and the text share a column however large each glyph is
//! drawn, and a line without a glyph keeps the column empty.

use cosmic::{
    Element,
    iced::{Alignment, Length, Padding},
    widget,
};

use crate::design::{self, list};

/// `glyph` centred in the list grid's icon column.
pub fn icon_slot<'a, Message: 'a>(glyph: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(glyph.into())
        .class(design::transparent())
        .center_x(Length::Fixed(list::ICON))
        .into()
}

/// The icon column holding nothing, for a line among glyph-led lines that
/// has no glyph of its own.
pub fn empty_icon_slot<'a, Message: 'a>() -> Element<'a, Message> {
    cosmic::iced::widget::Space::new()
        .width(Length::Fixed(list::ICON))
        .into()
}

/// `glyph` in the icon column and `content` on the label column, centred on
/// one line. Without a glyph the column stays empty, so `content` still
/// starts on the label column.
pub fn leading<'a, Message: 'a>(
    glyph: Option<Element<'a, Message>>,
    content: impl Into<Element<'a, Message>>,
) -> widget::Row<'a, Message, cosmic::Theme> {
    widget::row::with_children(vec![
        glyph.map_or_else(empty_icon_slot, icon_slot),
        content.into(),
    ])
    .spacing(list::GAP)
    .align_y(Alignment::Center)
}

/// As [`leading`], for content that may wrap onto further lines, such as a
/// title of two lines: the glyph is centred on the first line, `line` tall,
/// rather than on the whole block.
pub fn leading_first_line<'a, Message: 'a>(
    glyph: Element<'a, Message>,
    content: impl Into<Element<'a, Message>>,
    line: f32,
) -> widget::Row<'a, Message, cosmic::Theme> {
    widget::row::with_children(vec![
        widget::container(glyph)
            .class(design::transparent())
            .center_x(Length::Fixed(list::ICON))
            .center_y(Length::Fixed(line))
            .into(),
        content.into(),
    ])
    .spacing(list::GAP)
    .align_y(Alignment::Start)
}

/// `content` on the label column of the lines above it: a caption, detail or
/// action beneath a [`leading`] line, measured from the same edge.
pub fn on_label_column<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(content.into())
        .class(design::transparent())
        .padding(Padding::ZERO.left(list::TEXT_INDENT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{layout, widget::Tree};
    use cosmic::iced::{Point, Rectangle, Size, Vector};

    fn leaves(node: &layout::Node, origin: Point, out: &mut Vec<Rectangle>) {
        let bounds = node.bounds() + Vector::new(origin.x, origin.y);
        if node.children().is_empty() {
            out.push(bounds);
        }
        for child in node.children() {
            leaves(child, bounds.position(), out);
        }
    }

    fn laid_out(mut element: Element<'_, ()>) -> Vec<Rectangle> {
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(240.0, 200.0)),
        );
        let mut parts = Vec::new();
        leaves(&node, Point::ORIGIN, &mut parts);
        parts
    }

    fn glyph(size: f32) -> Element<'static, ()> {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(size))
            .height(Length::Fixed(size))
            .into()
    }

    fn text_box() -> Element<'static, ()> {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(80.0))
            .height(Length::Fixed(design::LINE_BODY))
            .into()
    }

    /// Whatever size a line's glyph is drawn at, its centre and the text
    /// after it land on the same columns, and a line without one starts its
    /// text there too.
    #[test]
    fn glyphs_of_every_size_share_the_icon_and_label_columns() {
        let sizes = [
            design::COMPACT_ICON_SIZE,
            design::LEADING_ICON_SIZE,
            design::ROW_ICON_SIZE,
        ];
        for size in sizes {
            let size = f32::from(size);
            let parts = laid_out(leading(Some(glyph(size)), text_box()).into());
            let glyph = parts
                .iter()
                .find(|part| part.width == size && part.height == size)
                .expect("the glyph");
            let text = parts
                .iter()
                .find(|part| part.width == 80.0)
                .expect("the text");
            assert_eq!(glyph.center_x(), list::ICON / 2.0, "{size}px glyph");
            assert_eq!(text.x, list::TEXT_INDENT, "text after a {size}px glyph");
            assert!(
                (glyph.center_y() - text.center_y()).abs() <= 0.5,
                "{glyph:?} beside {text:?}"
            );
        }
        let parts = laid_out(leading(None, text_box()).into());
        let text = parts
            .iter()
            .find(|part| part.width == 80.0)
            .expect("the text");
        assert_eq!(text.x, list::TEXT_INDENT);
    }

    #[test]
    fn a_wrapping_line_centres_its_glyph_on_its_first_line() {
        let block = cosmic::iced::widget::Space::new()
            .width(Length::Fixed(80.0))
            .height(Length::Fixed(2.0 * design::LINE_BODY));
        let parts = laid_out(leading_first_line(glyph(16.0), block, design::LINE_BODY).into());
        let glyph = parts
            .iter()
            .find(|part| part.width == 16.0)
            .expect("the glyph");
        let text = parts
            .iter()
            .find(|part| part.width == 80.0)
            .expect("the text");
        assert_eq!(glyph.center_x(), list::ICON / 2.0);
        assert_eq!(glyph.center_y(), design::LINE_BODY / 2.0);
        assert_eq!(text.x, list::TEXT_INDENT);
        assert_eq!(text.y, 0.0);
    }

    #[test]
    fn content_beneath_starts_on_the_label_column() {
        let parts = laid_out(on_label_column(text_box()).into());
        assert_eq!(parts[0].x, list::TEXT_INDENT);
    }
}
