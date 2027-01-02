//! One row of a navigation or choice list, on the shared list grid.
//!
//! Every row is the same height, insets its icon by the same amount and
//! starts its label on the same column; see [`crate::design::list`]. Each
//! part of the row is centred by its own box rather than placed by padding,
//! so a 16px icon and an 18px line box share one centre line however tall the
//! row is.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{Alignment, Length, Padding},
    widget,
};

use super::Icon;
use crate::design::{self, list};

/// A list row under construction. Mount it with [`ListRow::into`].
pub struct ListRow<'a, Message> {
    icon: Option<Element<'a, Message>>,
    label: Element<'a, Message>,
    caption: Option<Element<'a, Message>>,
    title_trailing: Vec<Element<'a, Message>>,
    trailing: Vec<Element<'a, Message>>,
    marks: Option<Element<'a, Message>>,
    actions: Option<(
        Element<'a, Message>,
        super::hover_reveal::Region,
        fn(&cosmic::Theme) -> cosmic::iced::Color,
    )>,
    name: Option<Cow<'a, str>>,
    description: Option<Cow<'a, str>>,
    id: Option<widget::Id>,
    selected: bool,
    menu: bool,
    on_press: Option<Message>,
    height: f32,
}

/// A row with an optional icon in the icon column and a one-line label that
/// fades at its end when the row is too narrow for it.
pub fn list_row<'a, Message: Clone + 'a>(
    icon: Option<Icon>,
    label: impl Into<Cow<'a, str>>,
) -> ListRow<'a, Message> {
    let label = label.into();
    ListRow {
        icon: icon.map(|icon| icon.handle().icon().size(design::ROW_ICON_SIZE).into()),
        name: Some(label.clone()),
        description: None,
        label: row_label(label),
        caption: None,
        title_trailing: Vec::new(),
        trailing: Vec::new(),
        marks: None,
        actions: None,
        id: None,
        selected: false,
        menu: false,
        on_press: None,
        height: design::ROW_HEIGHT,
    }
}

/// The button of a one-line row that draws `content` of its own, standing
/// where a [`list_row`]'s does: for a line in the marks of its surface, such as
/// a [`file_line`](super::file_line). Set its name, and its class where the
/// row can be selected.
pub fn row_button<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
) -> widget::button::Button<'a, Message> {
    widget::button::custom(
        widget::container(content.into())
            .class(design::transparent())
            .height(Length::Fill)
            .align_y(Alignment::Center),
    )
    .class(crate::sidebar::sidebar_button_style(false))
    .padding([0.0, list::INSET])
    .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
    .width(Length::Fill)
}

/// The label a [`list_row`] draws: body text on one line in its line box.
pub fn row_label<'a, Message: 'a>(label: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    super::fade_text(label).width(Length::Fill).into()
}

impl<'a, Message: Clone + 'a> ListRow<'a, Message> {
    /// Replaces the icon with other content for the icon column, such as a
    /// glyph tinted by the state it shows. It is centred in the column.
    pub fn icon_element(mut self, icon: impl Into<Element<'a, Message>>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// Replaces the label with other one-line content, such as a label with
    /// its search matches marked. It is centred like the plain label.
    pub fn label(mut self, label: impl Into<Element<'a, Message>>) -> Self {
        self.label = label.into();
        self
    }

    /// Adds a second line under the label, on the same text column, in the
    /// caption role. The row grows to [`list::two_line_height()`] and stays
    /// centred; a dense row stays dense only while it has one line.
    pub fn caption(self, caption: impl Into<Cow<'a, str>> + 'a) -> Self {
        self.caption_fading(caption, super::FadeEdge::End)
    }

    /// Like [`ListRow::caption`], for a path: one too long for the row loses
    /// its start, which its neighbours share, and keeps the end that tells
    /// them apart.
    pub fn caption_path(self, path: impl Into<Cow<'a, str>> + 'a) -> Self {
        self.caption_fading(path, super::FadeEdge::Start)
    }

    fn caption_fading(
        mut self,
        caption: impl Into<Cow<'a, str>> + 'a,
        edge: super::FadeEdge,
    ) -> Self {
        self.caption = Some(
            super::FadeText::caption(caption)
                .edge(edge)
                .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
                    list::caption_line().into(),
                ))
                .width(Length::Fill)
                .into(),
        );
        self.height = list::two_line_height();
        self
    }

    /// Replaces the second line with other one-line content, such as a row of
    /// state chips. It is set in a [`list::caption_line()`] box like a caption.
    pub fn caption_element(mut self, caption: impl Into<Element<'a, Message>>) -> Self {
        self.caption = Some(
            widget::container(caption.into())
                .class(design::transparent())
                .height(Length::Fixed(list::caption_line()))
                .width(Length::Fill)
                .align_y(Alignment::Center)
                .into(),
        );
        self.height = list::two_line_height();
        self
    }

    /// Adds an element at the trailing end of the label (first) line so the
    /// caption below keeps the full row width.
    pub fn title_trailing(mut self, element: impl Into<Element<'a, Message>>) -> Self {
        self.title_trailing.push(element.into());
        self
    }

    /// Adds an element after the label, such as a count or a status mark.
    /// Trailing elements end at the row's inset.
    pub fn trailing(mut self, element: impl Into<Element<'a, Message>>) -> Self {
        self.trailing.push(element.into());
        self
    }

    /// Ends the label with marks, such as a pull request's checks and state.
    /// The label runs up to them, and to the row's end while there are none.
    /// They come before any [`ListRow::trailing`] element.
    pub fn marks(mut self, marks: impl Into<Element<'a, Message>>) -> Self {
        self.marks = Some(marks.into());
        self
    }

    /// Shows `actions` over the end of the label and its marks, on the row's
    /// own fill over `ground`, while the pointer is over `region` or one of
    /// them has keyboard focus; see [`row_end`](super::row_end). Wrap the
    /// mounted row in [`hover_reveal::region`](super::hover_reveal::region)
    /// with the same `region`.
    pub fn hover_actions(
        mut self,
        actions: impl Into<Element<'a, Message>>,
        region: &super::hover_reveal::Region,
        ground: fn(&cosmic::Theme) -> cosmic::iced::Color,
    ) -> Self {
        self.actions = Some((actions.into(), region.clone(), ground));
        self
    }

    /// The row's accessible name, when it says more than the label does.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The row's accessible description, for secondary detail such as a raw
    /// schedule expression that hover reveals to pointer users.
    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the row's accessible description when `description` is `Some`.
    pub fn description_maybe(mut self, description: Option<impl Into<Cow<'a, str>>>) -> Self {
        self.description = description.map(Into::into);
        self
    }

    /// The row's widget ID, for moving focus to it.
    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Draws the row as a menu's or a picker's: filled while the keyboard is
    /// on it rather than ringed, and not filled for being selected, so mark
    /// a picker's current choice with a check mark. See
    /// [`crate::sidebar::menu_row_style`].
    pub fn menu(mut self) -> Self {
        self.menu = true;
        self
    }

    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    /// Presses send `message` when there is one; without one the row is
    /// drawn disabled.
    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// One dense row high, for lists inside popovers and panels.
    pub fn dense(mut self) -> Self {
        if self.caption.is_none() {
            self.height = design::DENSE_ROW_HEIGHT;
        }
        self
    }

    /// The row as text alone, for one among rows that can be pressed that
    /// leads nowhere: on their grid, but neither a button nor dimmed like one
    /// that is disabled.
    pub fn as_text(self) -> Element<'a, Message> {
        let height = self.height;
        let (content, .., flush_actions) = self.content();
        widget::container(content)
            .class(design::transparent())
            .padding(row_padding(flush_actions))
            .height(Length::Fixed(height))
            .width(Length::Fill)
            .into()
    }

    fn content(
        self,
    ) -> (
        Element<'a, Message>,
        Option<Cow<'a, str>>,
        Option<Cow<'a, str>>,
        Option<widget::Id>,
        bool,
        Option<Message>,
        bool,
    ) {
        let centred = |element: Element<'a, Message>, width: Length| -> Element<'a, Message> {
            widget::container(element)
                .class(design::transparent())
                .width(width)
                .height(Length::Fill)
                .align_y(Alignment::Center)
                .into()
        };
        let mut children = Vec::with_capacity(2 + self.trailing.len());
        if let Some(icon) = self.icon {
            children.push(
                widget::container(icon)
                    .class(design::transparent())
                    .center_x(Length::Fixed(list::ICON))
                    .center_y(Length::Fill)
                    .into(),
            );
        }
        let label = if self.title_trailing.is_empty() {
            self.label
        } else {
            let mut line = Vec::with_capacity(1 + self.title_trailing.len());
            line.push(self.label);
            line.extend(self.title_trailing);
            widget::row::with_children(line)
                .spacing(list::GAP)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into()
        };
        let text = match self.caption {
            Some(caption) => widget::column::with_children(vec![label, caption])
                .width(Length::Fill)
                .into(),
            None => label,
        };
        let flush_actions = self.actions.is_some() && self.trailing.is_empty();
        let text = if self.marks.is_some() || self.actions.is_some() {
            let mut end = super::row_end(text, self.marks)
                .gap(list::GAP)
                .height(Length::Fill);
            if flush_actions {
                end = end.end_inset(list::INSET);
            }
            if let Some((actions, region, ground)) = self.actions {
                end = end.actions(
                    actions,
                    &region,
                    super::RowFill {
                        ground,
                        selected: self.selected,
                    },
                );
            }
            end.into()
        } else {
            text
        };
        children.push(centred(text, Length::Fill));
        for element in self.trailing {
            children.push(centred(element, Length::Shrink));
        }
        let row = widget::row::with_children(children)
            .spacing(list::GAP)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .height(Length::Fixed(self.height));
        (
            row.into(),
            self.name,
            self.description,
            self.id,
            self.selected,
            self.on_press,
            flush_actions,
        )
    }
}

/// A row's inset at both ends, but for actions revealed flush with its end.
fn row_padding(flush_actions: bool) -> Padding {
    Padding::from([0.0, list::INSET]).right(if flush_actions { 0.0 } else { list::INSET })
}

impl<'a, Message: Clone + 'a> From<ListRow<'a, Message>> for Element<'a, Message> {
    fn from(row: ListRow<'a, Message>) -> Self {
        let (height, menu) = (row.height, row.menu);
        let (content, name, description, id, selected, on_press, flush_actions) = row.content();
        let mut button = widget::button::custom(content)
            .class(if menu {
                crate::sidebar::menu_row_style()
            } else {
                crate::sidebar::sidebar_button_style(selected)
            })
            .selected(selected)
            .current(selected)
            .padding(row_padding(flush_actions))
            .height(Length::Fixed(height))
            .width(Length::Fill)
            .on_press_maybe(on_press);
        if let Some(name) = name {
            button = button.name(name);
        }
        if let Some(description) = description {
            button = button.description(description);
        }
        if let Some(id) = id {
            button = button.id(id);
        }
        button.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{layout, widget::Tree};
    use cosmic::iced::{Rectangle, Size};

    /// Every leaf of a laid-out tree, with absolute bounds.
    fn leaves(node: &layout::Node, origin: cosmic::iced::Point, out: &mut Vec<Rectangle>) {
        let bounds = node.bounds() + cosmic::iced::Vector::new(origin.x, origin.y);
        if node.children().is_empty() {
            out.push(bounds);
        }
        for child in node.children() {
            leaves(child, bounds.position(), out);
        }
    }

    fn layout_row(mut element: Element<'_, ()>, width: f32) -> layout::Node {
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 400.0)),
        )
    }

    #[test]
    fn icon_and_label_share_the_row_centre_line_and_columns() {
        for dense in [false, true] {
            let mut row = list_row::<()>(Some(Icon::Settings), "Appearance").on_press(());
            if dense {
                row = row.dense();
            }
            let node = layout_row(row.into(), 180.0);
            let height = node.size().height;
            assert_eq!(
                height,
                if dense {
                    design::DENSE_ROW_HEIGHT
                } else {
                    design::ROW_HEIGHT
                }
            );
            let mut parts = Vec::new();
            leaves(&node, cosmic::iced::Point::ORIGIN, &mut parts);
            // The icon is the square leaf; the label is the line box.
            let icon = parts
                .iter()
                .find(|part| part.width == list::ICON && part.height == list::ICON)
                .expect("an icon box");
            let label = parts
                .iter()
                .find(|part| part.height == design::LINE_BODY)
                .expect("a label line box");
            let centre = height / 2.0;
            assert!(
                (icon.center_y() - centre).abs() <= 0.5,
                "{icon:?} in {height}"
            );
            assert!(
                (label.center_y() - centre).abs() <= 0.5,
                "{label:?} in {height}"
            );
            assert_eq!(icon.x, list::INSET);
            assert_eq!(label.x, list::label_offset());
        }
    }

    #[test]
    fn a_two_line_row_centres_its_text_block_on_the_text_column() {
        let row = list_row::<()>(Some(Icon::Settings), "#12 Group the sidebar")
            .caption("feature/sections · 5 changes")
            .trailing(widget::Space::new().width(40).height(16));
        let node = layout_row(row.into(), 240.0);
        assert_eq!(node.size().height, list::two_line_height());
        let mut parts = Vec::new();
        leaves(&node, cosmic::iced::Point::ORIGIN, &mut parts);
        let label = parts
            .iter()
            .find(|part| part.height == design::LINE_BODY)
            .expect("label");
        let caption = parts
            .iter()
            .find(|part| part.height == list::caption_line() && part.width > 40.0)
            .expect("caption");
        assert_eq!(label.x, caption.x, "both lines start on the text column");
        assert_eq!(label.x, list::label_offset());
        let block = (label.y + caption.y + caption.height) / 2.0;
        assert!((block - list::two_line_height() / 2.0).abs() <= 0.5);
        assert!(caption.y >= label.y + label.height);
    }

    #[test]
    fn a_row_of_text_alone_keeps_the_grid_of_one_to_press() {
        let row = || list_row::<()>(None, "Approved").caption("On laptop");
        let parts = |element: Element<'_, ()>| {
            let mut parts = Vec::new();
            let node = layout_row(element, 240.0);
            leaves(&node, cosmic::iced::Point::ORIGIN, &mut parts);
            (node.size(), parts)
        };
        assert_eq!(parts(row().as_text()), parts(row().on_press(()).into()));
    }

    #[test]
    fn a_long_label_stays_on_one_line_inside_the_row() {
        let row = list_row::<()>(
            Some(Icon::Settings),
            "A category whose name is much longer than the rail",
        )
        .trailing(widget::Space::new().width(6).height(6));
        let node = layout_row(row.into(), 120.0);
        assert_eq!(node.size(), Size::new(120.0, design::ROW_HEIGHT));
        let mut parts = Vec::new();
        leaves(&node, cosmic::iced::Point::ORIGIN, &mut parts);
        for part in parts {
            assert!(part.x + part.width <= 120.0 - list::INSET + 0.5, "{part:?}");
            assert!(part.y >= 0.0 && part.y + part.height <= design::ROW_HEIGHT);
        }
    }

    #[test]
    fn hover_actions_without_trailing_sit_flush_with_the_rows_right_edge() {
        let region = super::super::hover_reveal::Region::new();
        let width = 220.0;
        let action_width = 28.0;
        let row = list_row::<()>(Some(Icon::Settings), "Pull request title")
            .marks(widget::Space::new().width(16).height(12))
            .hover_actions(
                widget::Space::new().width(action_width).height(28),
                &region,
                |_| cosmic::iced::Color::BLACK,
            )
            .dense()
            .on_press(());
        let node = layout_row(row.into(), width);
        assert_eq!(node.size(), Size::new(width, design::DENSE_ROW_HEIGHT));
        let mut parts = Vec::new();
        leaves(&node, cosmic::iced::Point::ORIGIN, &mut parts);
        let mark = parts
            .iter()
            .find(|part| (part.width - 16.0).abs() < 0.5 && (part.height - 12.0).abs() < 0.5)
            .expect("resting mark");
        let action = parts
            .iter()
            .find(|part| {
                (part.width - action_width).abs() < 0.5 && (part.height - 28.0).abs() < 0.5
            })
            .expect("hover action");
        assert!(
            ((mark.x + mark.width) - (width - list::INSET)).abs() < 0.5,
            "resting marks stay inset by list::INSET: {mark:?}"
        );
        assert!(
            ((action.x + action.width) - width).abs() < 0.5,
            "hover action sits flush with row right edge: {action:?}"
        );
    }
}
