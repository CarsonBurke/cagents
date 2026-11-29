//! A row's title across the whole row, with what the row shows at its end
//! drawn over the title's end rather than kept beside it.
//!
//! A list row's title used to stop short of the row's end to leave room for
//! things that were not there: an indicator slot held empty, or the width of
//! the actions a hover would reveal. Here the title takes every pixel its
//! row has to give it. Marks that are present, such as a spinner or an
//! unread count, end the row and the title fades out before them; marks
//! that are absent cost nothing, not even the gap before them. Actions
//! revealed by a hover or by keyboard focus are drawn over the end of the
//! title, on the row's own opaque fill, which fades in over the title so it
//! does not end in a hard cut. Nothing is laid out again when they come and
//! go: only how far the visible title reaches changes.
//!
//! The actions stay in the focus order and the accessibility tree while
//! they are hidden, as [`hover_reveal`](super::hover_reveal) says; focusing
//! one reveals them. While they show, the pointer over them reaches them and
//! not the title beneath, so the title's tooltip does not open over theirs.

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay,
    renderer::{self, Renderer as _},
    widget::{Operation, Tree, operation, tree},
};
use cosmic::iced::{Color, Event, Length, Point, Rectangle, Size, Vector, mouse, window};
use cosmic::{Element, Renderer, Theme};

use super::hover_reveal::Region;

const TITLE: usize = 0;
const MARKS: usize = 1;
const ACTIONS: usize = 2;

/// How far the actions' fill fades in over the title before it is opaque:
/// as far as a [`FadeText`](super::FadeText) fades a title that runs out of
/// room, so the two ends read alike.
const LEAD: f32 = crate::interaction::OVERFLOW_FADE;

/// What a row is drawn on, for actions laid over its end to paint the same
/// colour the row shows there.
#[derive(Clone, Copy)]
pub struct RowFill {
    /// The opaque surface the row sits on.
    pub ground: fn(&Theme) -> Color,
    /// Whether the row is drawn selected.
    pub selected: bool,
}

impl RowFill {
    /// The colour a [`sidebar_button_style`](crate::sidebar::sidebar_button_style)
    /// row shows over its ground, opaque.
    pub fn color(self, theme: &Theme, hovered: bool) -> Color {
        crate::sidebar::opaque_row_fill(theme, (self.ground)(theme), hovered, self.selected)
    }
}

/// `title` across the row, ended by `marks` when there are any.
pub fn row_end<'a, Message: 'a>(
    title: impl Into<Element<'a, Message>>,
    marks: Option<Element<'a, Message>>,
) -> RowEnd<'a, Message> {
    RowEnd {
        title: title.into(),
        marks,
        gap: 0.0,
        actions: None,
    }
}

/// A [`row_end`] under construction.
pub struct RowEnd<'a, Message> {
    title: Element<'a, Message>,
    marks: Option<Element<'a, Message>>,
    gap: f32,
    actions: Option<(Element<'a, Message>, Region, RowFill)>,
}

impl<'a, Message: 'a> RowEnd<'a, Message> {
    /// Between the title and marks that are present.
    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    /// `actions`, ending where the marks do, drawn over them and the end of
    /// the title on `fill` while the pointer is over `region` or one of them
    /// has keyboard focus.
    pub fn actions(
        mut self,
        actions: impl Into<Element<'a, Message>>,
        region: &Region,
        fill: RowFill,
    ) -> Self {
        self.actions = Some((actions.into(), region.clone(), fill));
        self
    }
}

impl<'a, Message: 'a> From<RowEnd<'a, Message>> for Element<'a, Message> {
    fn from(row: RowEnd<'a, Message>) -> Self {
        let empty = || cosmic::widget::Space::new().into();
        let (actions, reveal) = match row.actions {
            Some((actions, region, fill)) => (actions, Some((region, fill))),
            None => (empty(), None),
        };
        Element::new(RowEndWidget {
            children: [row.title, row.marks.unwrap_or_else(empty), actions],
            gap: row.gap,
            reveal,
        })
    }
}

struct RowEndWidget<'a, Message> {
    /// The title, the marks or an empty space, and the actions or an empty
    /// space: always three, so a mark coming or going never moves another
    /// child's state.
    children: [Element<'a, Message>; 3],
    gap: f32,
    reveal: Option<(Region, RowFill)>,
}

#[derive(Default)]
struct State {
    /// Whether an action holds keyboard focus, read on each redraw.
    focused: bool,
    /// Whether the actions showed at the last event, which decides whether
    /// their overlays, such as a tooltip, may show.
    revealed: bool,
}

impl<Message> RowEndWidget<'_, Message> {
    fn revealed(&self, tree: &Tree) -> bool {
        self.reveal
            .as_ref()
            .is_some_and(|(region, _)| region.hovered())
            || tree.state.downcast_ref::<State>().focused
    }

    /// What the actions cover while they show: from a fade's length before
    /// the start of them or of the marks, whichever is further in, to the
    /// end of the row, and at least the row's height.
    fn cover(&self, layout: Layout<'_>) -> Rectangle {
        let bounds = layout.bounds();
        let marks = nth(layout, MARKS).bounds();
        let actions = nth(layout, ACTIONS).bounds();
        let start = if marks.width > 0.0 {
            actions.x.min(marks.x)
        } else {
            actions.x
        };
        let top = bounds.y.min(actions.y);
        let bottom = (bounds.y + bounds.height).max(actions.y + actions.height);
        Rectangle {
            x: start - LEAD,
            y: top,
            width: bounds.x + bounds.width - (start - LEAD),
            height: bottom - top,
        }
    }

    /// The cursor the title and the marks see: none over what the shown
    /// actions cover, and none at all for marks the actions hide.
    fn beneath(
        &self,
        revealed: bool,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) -> [mouse::Cursor; 2] {
        if !revealed {
            return [cursor; 2];
        }
        let title = if cursor.is_over(self.cover(layout)) {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };
        [title, mouse::Cursor::Unavailable]
    }
}

impl<Message> Widget<Message, Theme, Renderer> for RowEndWidget<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let max = limits.max();
        let compression = limits.compression();
        let [title, marks, actions] = &mut self.children;
        let [title_tree, marks_tree, actions_tree] = &mut tree.children[..] else {
            unreachable!("three children");
        };
        let marks = marks.as_widget_mut().layout(
            marks_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, max),
        );
        let marks_width = marks.size().width;
        let gap = if marks_width > 0.0 { self.gap } else { 0.0 };
        let room = (max.width - marks_width - gap).max(0.0);
        let title = title.as_widget_mut().layout(
            title_tree,
            renderer,
            &layout::Limits::with_compression(Size::ZERO, Size::new(room, max.height), compression),
        );
        let natural = title.size().width.min(room) + gap + marks_width;
        let width = if max.width.is_finite() {
            max.width.max(natural)
        } else {
            natural
        };
        // The actions show over the row rather than in it, so its height is
        // the title's and the marks': revealing them grows nothing.
        let height = title.size().height.max(marks.size().height);
        let size = limits.resolve(Length::Fill, Length::Shrink, Size::new(width, height));
        let actions = actions.as_widget_mut().layout(
            actions_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(size.width, max.height)),
        );
        let centred = |node: &layout::Node| (size.height - node.size().height) / 2.0;
        let title_y = centred(&title);
        let marks_at = Point::new(size.width - marks_width, centred(&marks));
        let actions_at = Point::new(size.width - actions.size().width, centred(&actions));
        layout::Node::with_children(
            size,
            vec![
                title.move_to(Point::new(0.0, title_y)),
                marks.move_to(marks_at),
                actions.move_to(actions_at),
            ],
        )
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // Marks the actions show over are what they cover, so only the
        // actions can then take focus or be found; without actions the marks
        // are the row's own.
        let shown = if self.reveal.is_some() {
            ACTIONS
        } else {
            MARKS
        };
        operation.traverse(&mut |operation| {
            for index in [TITLE, shown] {
                self.children[index].as_widget_mut().operate(
                    &mut tree.children[index],
                    nth(layout, index),
                    renderer,
                    operation,
                );
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if self.reveal.is_some() {
            if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                let mut count = operation::focusable::count();
                self.children[ACTIONS].as_widget_mut().operate(
                    &mut tree.children[ACTIONS],
                    nth(layout, ACTIONS),
                    renderer,
                    &mut operation::black_box(&mut count),
                );
                tree.state.downcast_mut::<State>().focused = match count.finish() {
                    operation::Outcome::Some(count) => count.focused.is_some(),
                    _ => false,
                };
            }
            let revealed = self.revealed(tree);
            tree.state.downcast_mut::<State>().revealed = revealed;
            // Hidden, the actions answer the keyboard, which reaches them only
            // through focus, but not the pointer, which presses the row.
            let pointer = matches!(event, Event::Mouse(_) | Event::Touch(_));
            let to_actions = if revealed || !pointer {
                cursor
            } else {
                mouse::Cursor::Unavailable
            };
            self.children[ACTIONS].as_widget_mut().update(
                &mut tree.children[ACTIONS],
                event,
                nth(layout, ACTIONS),
                to_actions,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            if shell.is_event_captured() {
                return;
            }
        }
        let revealed = self.reveal.is_some() && tree.state.downcast_ref::<State>().revealed;
        let cursors = self.beneath(revealed, layout, cursor);
        for (index, cursor) in [TITLE, MARKS].into_iter().zip(cursors) {
            self.children[index].as_widget_mut().update(
                &mut tree.children[index],
                event,
                nth(layout, index),
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let revealed = self.reveal.is_some() && self.revealed(tree);
        if revealed {
            let interaction = self.children[ACTIONS].as_widget().mouse_interaction(
                &tree.children[ACTIONS],
                nth(layout, ACTIONS),
                cursor,
                viewport,
                renderer,
            );
            if interaction != mouse::Interaction::None {
                return interaction;
            }
        }
        let cursors = self.beneath(revealed, layout, cursor);
        [TITLE, MARKS]
            .into_iter()
            .zip(cursors)
            .map(|(index, cursor)| {
                self.children[index].as_widget().mouse_interaction(
                    &tree.children[index],
                    nth(layout, index),
                    cursor,
                    viewport,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let revealed = self.reveal.is_some() && self.revealed(tree);
        let [title_cursor, marks_cursor] = self.beneath(revealed, layout, cursor);
        self.children[TITLE].as_widget().draw(
            &tree.children[TITLE],
            renderer,
            theme,
            style,
            nth(layout, TITLE),
            title_cursor,
            viewport,
        );
        let Some((region, fill)) = self.reveal.as_ref().filter(|_| revealed) else {
            self.children[MARKS].as_widget().draw(
                &tree.children[MARKS],
                renderer,
                theme,
                style,
                nth(layout, MARKS),
                marks_cursor,
                viewport,
            );
            return;
        };
        let cover = self.cover(layout);
        let Some(clip) = cover.intersection(viewport) else {
            return;
        };
        // A layer of its own draws the fill over the title's text, which a
        // quad in the title's layer would go beneath.
        renderer.with_layer(clip, |renderer| {
            let color = fill.color(theme, region.hovered());
            let lead = Rectangle {
                width: LEAD,
                ..cover
            };
            crate::interaction::fade_into_end(renderer, lead, color);
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle {
                        x: cover.x + LEAD,
                        width: cover.width - LEAD,
                        ..cover
                    },
                    ..Default::default()
                },
                color,
            );
            self.children[ACTIONS].as_widget().draw(
                &tree.children[ACTIONS],
                renderer,
                theme,
                style,
                nth(layout, ACTIONS),
                cursor,
                viewport,
            );
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let revealed = self.reveal.is_some() && tree.state.downcast_ref::<State>().revealed;
        let shown = if revealed { ACTIONS } else { MARKS };
        let layouts: Vec<Layout<'b>> = (0..3).map(|index| nth(layout, index)).collect();
        let overlays: Vec<_> = self
            .children
            .iter_mut()
            .zip(tree.children.iter_mut())
            .zip(layouts)
            .enumerate()
            .filter(|(index, _)| *index == TITLE || *index == shown)
            .filter_map(|(_, ((child, tree), layout))| {
                child
                    .as_widget_mut()
                    .overlay(tree, layout, renderer, viewport, translation)
            })
            .collect();
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        // The row's own name already says what marks under actions show.
        let shown = if self.reveal.is_some() {
            ACTIONS
        } else {
            MARKS
        };
        iced_accessibility::A11yTree::join(
            [TITLE, shown]
                .into_iter()
                .map(|index| {
                    self.children[index].as_widget().a11y_nodes(
                        nth(layout, index),
                        &tree.children[index],
                        cursor,
                    )
                })
                .collect::<Vec<_>>()
                .into_iter(),
        )
    }
}

fn nth(layout: Layout<'_>, index: usize) -> Layout<'_> {
    layout
        .children()
        .nth(index)
        .expect("laid out child")
        .with_virtual_offset(layout.virtual_offset())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget;

    const WIDTH: f32 = 200.0;
    const GAP: f32 = 8.0;

    fn fixed<'a>(width: f32, height: f32) -> Element<'a, ()> {
        widget::Space::new().width(width).height(height).into()
    }

    fn title<'a>() -> Element<'a, ()> {
        widget::Space::new().width(Length::Fill).height(16).into()
    }

    /// The bounds of the row, its title, its marks and its actions.
    fn laid_out(row: RowEnd<'_, ()>) -> [Rectangle; 4] {
        let mut element: Element<'_, ()> = row.into();
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(WIDTH, 40.0)),
        );
        let layout = Layout::new(&node);
        [
            layout.bounds(),
            nth(layout, TITLE).bounds(),
            nth(layout, MARKS).bounds(),
            nth(layout, ACTIONS).bounds(),
        ]
    }

    fn fill() -> RowFill {
        RowFill {
            ground: |_| Color::BLACK,
            selected: false,
        }
    }

    #[test]
    fn a_title_without_marks_takes_the_whole_row_and_no_gap() {
        for marks in [None, Some(fixed(0.0, 0.0))] {
            let [row, title, ..] = laid_out(row_end(title(), marks).gap(GAP));
            assert_eq!(row.width, WIDTH);
            assert_eq!((title.x, title.width), (0.0, WIDTH));
        }
    }

    #[test]
    fn marks_end_the_row_and_the_title_ends_a_gap_before_them() {
        let [row, title, marks, _] = laid_out(row_end(title(), Some(fixed(20.0, 12.0))).gap(GAP));
        assert_eq!(marks.x + marks.width, WIDTH);
        assert_eq!(title.width, WIDTH - 20.0 - GAP);
        // Each is centred on the row.
        assert_eq!(row.height, 16.0);
        assert_eq!(marks.y, 2.0);
    }

    /// Actions are laid over the row's end and take nothing from it: the
    /// title and the marks are where they are without them, and the row is
    /// no taller for the actions being taller than its title.
    #[test]
    fn actions_end_with_the_row_and_move_nothing_in_it() {
        let region = Region::new();
        for marks in [None, Some(20.0)] {
            let marks_of = || marks.map(|width| fixed(width, 12.0));
            let plain = laid_out(row_end(title(), marks_of()).gap(GAP));
            let [row, title, marks, actions] = laid_out(
                row_end(title(), marks_of())
                    .gap(GAP)
                    .actions(fixed(60.0, 28.0), &region, fill()),
            );
            assert_eq!([row, title, marks], plain[..3]);
            assert_eq!(actions.x + actions.width, WIDTH);
            assert_eq!(actions.width, 60.0);
            assert_eq!(actions.y, -6.0, "centred on the row, over its edges");
        }
    }

    /// While actions show, the pointer over them is theirs: the title
    /// beneath, and its tooltip, do not see it, and marks hidden under the
    /// actions see no pointer at all. Away from them the title still does.
    #[test]
    fn the_title_beneath_shown_actions_sees_no_pointer() {
        let region = Region::new();
        let mut widget = RowEndWidget {
            children: [title(), fixed(20.0, 12.0), fixed(60.0, 28.0)],
            gap: GAP,
            reveal: Some((region.clone(), fill())),
        };
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        let node = widget.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(WIDTH, 40.0)),
        );
        let layout = Layout::new(&node);
        let over_actions = mouse::Cursor::Available(Point::new(WIDTH - 10.0, 8.0));
        let over_title = mouse::Cursor::Available(Point::new(20.0, 8.0));
        assert_eq!(
            widget.beneath(false, layout, over_actions),
            [over_actions; 2],
            "hidden actions leave the row its pointer"
        );
        assert_eq!(
            widget.beneath(true, layout, over_actions),
            [mouse::Cursor::Unavailable; 2]
        );
        assert_eq!(
            widget.beneath(true, layout, over_title),
            [over_title, mouse::Cursor::Unavailable]
        );
        // The cover fades in a fade's length before the actions.
        let cover = widget.cover(layout);
        assert_eq!(cover.x, WIDTH - 60.0 - LEAD);
        assert_eq!(cover.x + cover.width, WIDTH);
    }
}
