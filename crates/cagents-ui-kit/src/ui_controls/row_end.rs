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
use cosmic::iced::{Color, Event, Length, Point, Rectangle, Size, Vector, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};

use super::hover_reveal::Region;
use crate::model::CardId;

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
    /// row shows over its ground, opaque: at rest, `hovered` by the pointer,
    /// or `pressed` by it.
    pub fn color(self, theme: &Theme, hovered: bool, pressed: bool) -> Color {
        let pointer = match (hovered, pressed) {
            (false, _) => 0.0,
            (true, false) => crate::sidebar::HOVERED_ROW_ALPHA,
            (true, true) => crate::sidebar::PRESSED_ROW_ALPHA,
        };
        crate::sidebar::opaque_row_fill(theme, (self.ground)(theme), pointer, self.selected)
    }
}

/// How [`RowEnd`] paints the opaque cover behind revealed actions.
#[derive(Clone, Copy)]
enum CoverFill {
    Row(RowFill),
    /// Matches a pane tab's surface (`tab_strip::tab_style`): selected tabs
    /// hold their selected tint under hover, unfocused tabs lift on hover,
    /// and both rest on the header's [`design::base`](crate::design::base).
    Tab {
        card: CardId,
        selected: bool,
        hovered: bool,
    },
}

impl CoverFill {
    fn color(self, theme: &Theme, hovered: bool, pressed: bool) -> Color {
        match self {
            Self::Row(fill) => fill.color(theme, hovered, pressed),
            Self::Tab {
                selected,
                hovered: tab_hovered,
                ..
            } => {
                let ground = crate::design::base(theme);
                let ink: Color = theme.current_container().on.into();
                let share = if selected {
                    crate::design::SELECTED_TINT
                } else if tab_hovered {
                    crate::design::HOVERED_TINT
                } else {
                    0.0
                };
                crate::design::mix(ground, ink, ink.a * share)
            }
        }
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
        end_inset: 0.0,
        height: Length::Shrink,
        actions: None,
    }
}

/// A [`row_end`] under construction.
pub struct RowEnd<'a, Message> {
    title: Element<'a, Message>,
    marks: Option<Element<'a, Message>>,
    gap: f32,
    end_inset: f32,
    height: Length,
    actions: Option<(Element<'a, Message>, Region, CoverFill)>,
}

impl<'a, Message: 'a> RowEnd<'a, Message> {
    /// Between the title and marks that are present.
    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    /// Insets the resting title and marks by `inset` from the row's trailing
    /// edge while keeping revealed actions and their cover flush to that edge,
    /// with the row's right corner radius.
    pub fn end_inset(mut self, inset: f32) -> Self {
        self.end_inset = inset.max(0.0);
        self
    }

    /// How tall the row end is. [`Length::Fill`] lets the actions' cover span
    /// the full height of the row that holds it.
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// `actions`, ending where the marks do, drawn over them and the end of
    /// the title on `fill` while the pointer is over `region` or one of them
    /// has keyboard focus.
    ///
    /// The row inside `region` must press as a whole: a press over it that
    /// no action takes is shown pressed in the actions' fill, as the row's
    /// button shows it.
    pub fn actions(
        mut self,
        actions: impl Into<Element<'a, Message>>,
        region: &Region,
        fill: RowFill,
    ) -> Self {
        self.actions = Some((actions.into(), region.clone(), CoverFill::Row(fill)));
        self
    }

    /// [`Self::actions`] on the surface of the tab of the pane `card`, which
    /// is dragged by its title but not by the actions over the end of it:
    /// selected tabs keep their selected tint when hovered, unfocused tabs
    /// lift on hover, and both rest on the header's background. `hovered`
    /// matches the tab container's own hovered state so cover and surface stay
    /// aligned on every frame.
    pub fn tab_actions(
        mut self,
        actions: impl Into<Element<'a, Message>>,
        region: &Region,
        card: CardId,
        selected: bool,
        hovered: bool,
    ) -> Self {
        self.actions = Some((
            actions.into(),
            region.clone(),
            CoverFill::Tab {
                card,
                selected,
                hovered,
            },
        ));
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
            end_inset: row.end_inset,
            height: row.height,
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
    end_inset: f32,
    height: Length,
    reveal: Option<(Region, CoverFill)>,
}

#[derive(Default)]
struct State {
    /// Whether an action holds keyboard focus, read on each redraw.
    focused: bool,
    /// Whether the actions showed at the last event, which decides whether
    /// their overlays, such as a tooltip, may show.
    revealed: bool,
    /// Whether the row is held down by a press the actions did not take,
    /// which the row's button shows in a deeper fill the actions' must match.
    pressed: bool,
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
        let x = (start - LEAD).max(bounds.x);
        Rectangle {
            x,
            y: top,
            width: bounds.x + bounds.width - x,
            height: bottom - top,
        }
    }

    /// Where the shown actions draw: what they [`cover`](Self::cover), and
    /// around it as far as a focused action's ring reaches past its bounds,
    /// within what is visible.
    fn layer(&self, layout: Layout<'_>, viewport: &Rectangle) -> Option<Rectangle> {
        super::ring_clip(self.cover(layout), viewport)
    }

    fn is_tab(&self) -> bool {
        matches!(self.reveal, Some((_, CoverFill::Tab { .. })))
    }

    /// The cursor the title and the marks see: none over what the shown
    /// actions cover, and none at all for marks the actions hide. On a pane
    /// tab, `TITLE` owns tab selection and drag-to-reorder, so only the
    /// actions' own bounds mask its cursor; the fade lead and any marks gap
    /// stay clickable and draggable.
    fn beneath(
        &self,
        revealed: bool,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) -> [mouse::Cursor; 2] {
        if !revealed {
            return [cursor; 2];
        }
        let masked = if self.is_tab() {
            nth(layout, ACTIONS).bounds()
        } else {
            self.cover(layout)
        };
        let title = if cursor.is_over(masked) {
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
        Size::new(Length::Fill, self.height)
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
        let resting_max = (max.width - self.end_inset).max(0.0);
        let marks = marks.as_widget_mut().layout(
            marks_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(resting_max, max.height)),
        );
        let marks_width = marks.size().width;
        let gap = if marks_width > 0.0 { self.gap } else { 0.0 };
        let room = (resting_max - marks_width - gap).max(0.0);
        let title = title.as_widget_mut().layout(
            title_tree,
            renderer,
            &layout::Limits::with_compression(Size::ZERO, Size::new(room, max.height), compression),
        );
        let natural = title.size().width.min(room) + gap + marks_width + self.end_inset;
        // The actions show over the row rather than in it, so its height is
        // the title's and the marks': revealing them grows nothing.
        let height = title.size().height.max(marks.size().height);
        // The row fills what it is given, unless it is asked to shrink or
        // given no end, when it is as wide as what it shows.
        let size = limits.resolve(Length::Fill, self.height, Size::new(natural, height));
        // Marks wider than the row overflow its end rather than its start.
        let size = Size {
            width: if size.width.is_finite() {
                size.width.max(natural)
            } else {
                natural
            },
            ..size
        };
        let actions = actions.as_widget_mut().layout(
            actions_tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(size.width, max.height)),
        );
        let centred = |node: &layout::Node| (size.height - node.size().height) / 2.0;
        let title_y = centred(&title);
        let marks_at = Point::new(size.width - self.end_inset - marks_width, centred(&marks));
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
            // A pointer inside the actions is over the tab, which shows them.
            // Said among the children, so that it follows the title's handle
            // also in a region that asks for a row's own calls first.
            if let Some((_, CoverFill::Tab { card, .. })) = self.reveal {
                crate::reorder::cover_handle(operation, nth(layout, ACTIONS), card);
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
            let actions_live = self
                .reveal
                .as_ref()
                .is_some_and(|(region, _)| region.actions_live())
                || tree.state.downcast_ref::<State>().focused;
            tree.state.downcast_mut::<State>().revealed = revealed;
            // Hidden, the actions answer the keyboard, which reaches them only
            // through focus, but not the pointer, which presses the row.
            // Revealed by hover, they do not take a pointer press until they
            // have been shown for at least a frame, so a first touch tap on an
            // unhovered row only reveals them (#8205).
            let pointer = matches!(event, Event::Mouse(_) | Event::Touch(_));
            let press = matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(touch::Event::FingerPressed { .. })
            );
            let to_actions = if !pointer || (revealed && (!press || actions_live)) {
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
                track_press(tree.state.downcast_mut(), event, false);
                return;
            }
        }
        let revealed = self.reveal.is_some() && tree.state.downcast_ref::<State>().revealed;
        let mut cursors = self.beneath(revealed, layout, cursor);
        // On a pane tab, if a pointer or touch press was not captured by the
        // actions (for instance a first touch tap before actions become live),
        // let the tab's title handle receive it so the tap still selects the
        // tab rather than falling into a dead zone.
        if revealed
            && self.is_tab()
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::ButtonReleased(_))
                    | Event::Touch(
                        touch::Event::FingerPressed { .. } | touch::Event::FingerLifted { .. }
                    )
            )
        {
            cursors[TITLE] = cursor;
        }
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
        if let Some((region, _)) = &self.reveal {
            // A press over the row that nothing in it takes presses the
            // row's button, which the region spans. A non-button filled_region
            // keeps its hover fill during a press, so its action cover must too.
            let row = !shell.is_event_captured() && region.hovered() && region.pressable();
            track_press(tree.state.downcast_mut(), event, row);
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
        let Some(clip) = self.layer(layout, viewport) else {
            return;
        };
        let cover = self.cover(layout);
        // A layer of its own draws the fill over the title's text, which a
        // quad in the title's layer would go beneath. Actions shown only for
        // keyboard focus are on the row's resting fill.
        let pressed = region.pressable() && tree.state.downcast_ref::<State>().pressed;
        renderer.with_layer(clip, |renderer| {
            let color = fill.color(theme, region.hovered(), pressed);
            let lead_width = LEAD.min(cover.width);
            let lead = Rectangle {
                width: lead_width,
                ..cover
            };
            crate::interaction::fade_into_end(renderer, lead, color);
            let opaque_width = (cover.width - lead_width).max(0.0);
            if opaque_width > 0.0 {
                let radius = if self.end_inset > 0.0 {
                    let r = theme.cosmic().corner_radii.radius_s;
                    [0.0, r[1], r[2], 0.0].into()
                } else {
                    0.0.into()
                };
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            x: cover.x + lead_width,
                            width: opaque_width,
                            ..cover
                        },
                        border: cosmic::iced::Border {
                            radius,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    color,
                );
            }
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
        let [title, marks, actions] = &mut self.children;
        let [title_tree, marks_tree, actions_tree] = &mut tree.children[..] else {
            unreachable!("three children");
        };
        let (end, end_tree, end_at) = if revealed {
            (actions, actions_tree, ACTIONS)
        } else {
            (marks, marks_tree, MARKS)
        };
        let title = title.as_widget_mut().overlay(
            title_tree,
            nth(layout, TITLE),
            renderer,
            viewport,
            translation,
        );
        let end = end.as_widget_mut().overlay(
            end_tree,
            nth(layout, end_at),
            renderer,
            viewport,
            translation,
        );
        match (title, end) {
            (Some(title), Some(end)) => {
                Some(overlay::Group::with_children(vec![title, end]).overlay())
            }
            (title, end) => title.or(end),
        }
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

/// Whether the row stays pressed after `event`: a press holds it when it
/// reached the `row`, and lifting or leaving lets it go, as its button does.
fn track_press(state: &mut State, event: &Event, row: bool) {
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        | Event::Touch(touch::Event::FingerPressed { .. }) => state.pressed = row,
        Event::Mouse(
            mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft,
        )
        | Event::Touch(touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. }) => {
            state.pressed = false;
        }
        _ => {}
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

    /// A row asked to shrink, or given no end, is as wide as what it shows
    /// rather than all it could have.
    #[test]
    fn a_shrinking_row_is_as_wide_as_its_content() {
        let renderer = super::super::accessibility_probe::headless_renderer();
        for limits in [
            layout::Limits::with_compression(
                Size::ZERO,
                Size::new(WIDTH, 40.0),
                Size::new(true, false),
            ),
            layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, 40.0)),
        ] {
            let mut element: Element<'_, ()> = row_end(fixed(50.0, 16.0), Some(fixed(20.0, 12.0)))
                .gap(GAP)
                .into();
            let mut tree = Tree::new(&element);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let layout = Layout::new(&node);
            assert_eq!(node.size().width, 50.0 + GAP + 20.0);
            let marks = nth(layout, MARKS).bounds();
            assert_eq!(marks.x + marks.width, node.size().width);
        }
    }

    /// Shown actions draw in a layer clipped around what they cover, which
    /// must leave room for a focused action's ring outside its bounds: at
    /// the row's end, and above and below actions taller than the title.
    #[test]
    fn a_focused_actions_ring_is_drawn_whole() {
        let region = Region::new();
        let mut widget = RowEndWidget {
            children: [title(), fixed(20.0, 12.0), fixed(60.0, 28.0)],
            gap: GAP,
            end_inset: 0.0,
            height: Length::Shrink,
            reveal: Some((region, CoverFill::Row(fill()))),
        };
        let renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        let node = widget.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(WIDTH, 40.0)),
        );
        let layout = Layout::new(&node);
        let viewport = Rectangle::new(Point::new(-100.0, -100.0), Size::new(1000.0, 1000.0));
        let actions = nth(layout, ACTIONS).bounds();
        let layer = widget.layer(layout, &viewport).expect("visible");
        let ring = actions.expand(crate::design::BORDER_WIDTH * 2.0);
        assert_eq!(layer.intersection(&ring), Some(ring));
        // Within what is visible, still.
        let visible = Rectangle::new(Point::ORIGIN, Size::new(WIDTH, 16.0));
        assert_eq!(
            widget
                .layer(layout, &visible)
                .map(|layer| visible.intersection(&layer) == Some(layer)),
            Some(true)
        );
    }

    /// The actions' fill deepens with the row's: hovered over resting, and
    /// pressed over hovered, the press held only while it was the row's.
    #[test]
    fn the_actions_fill_follows_a_press_on_the_row() {
        let theme = Theme::dark();
        let fill = RowFill {
            ground: |_| Color::BLACK,
            selected: true,
        };
        let luma = |color: Color| color.r + color.g + color.b;
        let [rest, hovered, pressed] = [(false, false), (true, false), (true, true)]
            .map(|(hovered, pressed)| luma(fill.color(&theme, hovered, pressed)));
        assert!(
            rest < hovered && hovered < pressed,
            "{rest} {hovered} {pressed}"
        );
        assert_eq!(
            fill.color(&theme, false, true),
            fill.color(&theme, false, false)
        );

        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let mut state = State::default();
        track_press(&mut state, &press, true);
        assert!(state.pressed);
        track_press(
            &mut state,
            &Event::Mouse(mouse::Event::CursorEntered),
            false,
        );
        assert!(state.pressed, "only a press, lift or leave changes it");
        track_press(&mut state, &release, false);
        assert!(!state.pressed);
        track_press(&mut state, &press, false);
        assert!(!state.pressed, "a press an action took is not the row's");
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
            end_inset: 0.0,
            height: Length::Shrink,
            reveal: Some((region.clone(), CoverFill::Row(fill()))),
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

    /// With `end_inset`, resting title and marks stop inset from the trailing
    /// edge while revealed actions and their cover sit flush against the edge.
    #[test]
    fn end_inset_keeps_resting_content_inset_and_actions_flush() {
        let region = Region::new();
        let inset = 8.0;
        let [row, title, marks, actions] = laid_out(
            row_end(title(), Some(fixed(20.0, 12.0)))
                .gap(GAP)
                .end_inset(inset)
                .height(Length::Fill)
                .actions(fixed(28.0, 28.0), &region, fill()),
        );
        assert_eq!(row.width, WIDTH);
        assert_eq!(row.height, 40.0);
        assert_eq!(marks.x + marks.width, WIDTH - inset);
        assert_eq!(title.width, WIDTH - inset - 20.0 - GAP);
        assert_eq!(
            actions.x + actions.width,
            WIDTH,
            "revealed actions sit flush against the trailing edge"
        );
        let [_, title_plain, _, actions_plain] = laid_out(
            row_end(super::tests::title(), None)
                .gap(GAP)
                .end_inset(inset)
                .actions(fixed(28.0, 28.0), &region, fill()),
        );
        assert_eq!(title_plain.width, WIDTH - inset);
        assert_eq!(actions_plain.x + actions_plain.width, WIDTH);
    }

    /// Pressing a `filled_region` row with hover-revealed actions keeps the
    /// row background and the action cover in the exact same fill colour
    /// instead of darkening only the action strip.
    #[test]
    fn pressing_a_filled_region_row_keeps_row_and_action_cover_in_one_fill() {
        use cosmic::iced::advanced::{Renderer as _, clipboard};

        let theme = Theme::dark();
        let fill = RowFill {
            ground: |_| Color::BLACK,
            selected: false,
        };
        let region = Region::new();
        let mut element: Element<'_, ()> = super::super::hover_reveal::filled_region(
            row_end(fixed(40.0, 12.0), None)
                .height(Length::Fill)
                .actions(fixed(48.0, 28.0), &region, fill),
            &region,
            fill,
            0.0,
        );
        let mut renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let extent = Rectangle::with_size(Size::new(WIDTH, 40.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(extent.size(), extent.size()),
        );
        let layout = Layout::new(&node);
        let pointer = mouse::Cursor::Available(Point::new(20.0, 20.0));
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let mut clipboard = clipboard::Null;
        // Hover then press on the non-action part of the row.
        for event in [
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(20.0, 20.0),
            }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                pointer,
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        renderer.reset(extent);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            layout,
            pointer,
            &extent,
        );
        let size = Size::new(WIDTH as u32, 40);
        use cosmic::iced::advanced::renderer::Headless;
        let pixels = renderer.screenshot(size, 1.0, Color::BLACK);
        let pixel_at = |x: u32, y: u32| -> [u8; 4] {
            let offset = ((y * size.width + x) * 4) as usize;
            pixels[offset..offset + 4].try_into().unwrap()
        };
        let row_fill = pixel_at(10, 20);
        let action_cover = pixel_at(size.width - 10, 20);
        assert_ne!(
            row_fill[..3],
            [0, 0, 0],
            "hovered filled_region row must paint over black ground"
        );
        assert_eq!(
            row_fill, action_cover,
            "row fill and action cover must match while a press is held"
        );
    }

    /// A first tap on an unhovered row arrives as a cursor move followed by a
    /// press at the same point before any frame has drawn the revealed actions:
    /// it must only reveal the actions without firing an action button, while a
    /// later press after a frame draws does fire the action (#8205).
    #[test]
    fn first_tap_on_unhovered_row_reveals_actions_without_pressing_them() {
        use cosmic::iced::advanced::{Renderer as _, clipboard};

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Msg {
            Remove,
        }

        let theme = Theme::dark();
        let fill = RowFill {
            ground: |_| Color::BLACK,
            selected: false,
        };
        let region = Region::new();
        let remove =
            widget::button::custom(widget::Space::new().width(48).height(28)).on_press(Msg::Remove);
        let mut element: Element<'_, Msg> = super::super::hover_reveal::filled_region(
            row_end(widget::Space::new().width(40).height(12), None)
                .height(Length::Fill)
                .actions(remove, &region, fill),
            &region,
            fill,
            0.0,
        );
        let mut renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let extent = Rectangle::with_size(Size::new(WIDTH, 40.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(extent.size(), extent.size()),
        );
        let layout = Layout::new(&node);
        let over_remove = Point::new(WIDTH - 16.0, 20.0);
        let cursor = mouse::Cursor::Available(over_remove);
        let mut clipboard = clipboard::Null;

        // First tap: move + press + release at the action point on an unhovered
        // row (no frame drawn yet) must reveal actions without firing Remove.
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::CursorMoved {
                position: over_remove,
            }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                cursor,
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        assert!(
            messages.is_empty(),
            "first tap on an unhovered row must not fire a hidden action: {messages:?}"
        );
        assert!(region.hovered(), "first tap reveals the row's actions");

        // Paint one frame showing the revealed actions.
        renderer.reset(extent);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            layout,
            cursor,
            &extent,
        );

        // Second tap after the actions have been shown fires Remove cleanly.
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                cursor,
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        assert_eq!(
            messages,
            vec![Msg::Remove],
            "second tap after a shown frame presses the revealed action"
        );
    }

    /// On a pane tab, revealing hover actions must not create a dead click zone
    /// in the fade lead beside the action buttons: clicking there still reaches
    /// the title button, while clicking an action button fires the action.
    #[test]
    fn tab_actions_keep_fade_lead_clickable_for_title() {
        use cosmic::iced::advanced::{Renderer as _, clipboard};

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Msg {
            Select,
            Close,
        }

        let theme = Theme::dark();
        let region = Region::new();
        let title = widget::button::custom(
            widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Msg::Select);
        let close = widget::button::custom(widget::Space::new().width(24).height(24))
            .padding(0)
            .on_press(Msg::Close);
        let mut element: Element<'_, Msg> = super::super::hover_reveal::region(
            row_end(title, None)
                .end_inset(6.0)
                .height(Length::Fill)
                .tab_actions(close, &region, CardId::new(), false, true),
            &region,
        );
        let mut renderer = super::super::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let extent = Rectangle::with_size(Size::new(WIDTH, 32.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(extent.size(), extent.size()),
        );
        let layout = Layout::new(&node);
        let mut clipboard = clipboard::Null;

        // Hover the tab and paint one frame so revealed actions are live.
        let over_lead = Point::new(WIDTH - 24.0 - 8.0, 16.0);
        let mut messages = Vec::new();
        {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: over_lead,
                }),
                layout,
                mouse::Cursor::Available(over_lead),
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        renderer.reset(extent);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            layout,
            mouse::Cursor::Available(over_lead),
            &extent,
        );

        // Clicking inside the 16px fade lead left of the action button selects the tab.
        for event in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Available(over_lead),
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        assert_eq!(messages, vec![Msg::Select]);

        // Clicking on the revealed action button fires Close rather than Select.
        messages.clear();
        let over_close = Point::new(WIDTH - 12.0, 16.0);
        for event in [
            Event::Mouse(mouse::Event::CursorMoved {
                position: over_close,
            }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Available(over_close),
                &renderer,
                &mut clipboard,
                &mut shell,
                &extent,
            );
        }
        assert_eq!(messages, vec![Msg::Close]);
    }
}
