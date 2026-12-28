//! A line under a scroll that says how much of its content is still below.

use super::*;
use crate::design;
use cosmic::iced::advanced::text::{self, Text};
use cosmic::iced::{Pixels, alignment};

/// The line's height, kept for as long as the content overflows, so that
/// scrolling to the end moves nothing under it.
fn notice_height() -> f32 {
    design::line_caption() + space::XXS
}

/// Says under a vertical scrollable how much of it is still out of view.
///
/// A reader who must see all of something before acting on it, such as a
/// change they are asked to allow, has to be told that there is more: a
/// scrollbar's thumb is easy to miss, and where the fold falls between two
/// lines nothing looks cut off.
///
/// `content` must be the scrollable itself, or wrap it without other
/// scrollables in between. `notice` words the line from the height still
/// below, in pixels. Content that fits has no line and takes no room for one.
pub fn more_below<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    notice: impl Fn(f32) -> String + 'a,
) -> Element<'a, Message> {
    Element::new(MoreBelow {
        content: content.into(),
        notice: Box::new(notice),
        on_end: None,
    })
}

/// [`more_below`], which also sends `on_end` while the end of the content is
/// on screen, whether it was scrolled there or fits. Pass `None` once that
/// was heard.
pub fn more_below_until_read<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    notice: impl Fn(f32) -> String + 'a,
    on_end: Option<Message>,
) -> Element<'a, Message> {
    Element::new(MoreBelow {
        content: content.into(),
        notice: Box::new(notice),
        on_end: on_end
            .map(|message| Box::new(move || message.clone()) as Box<dyn Fn() -> Message + 'a>),
    })
}

struct MoreBelow<'a, Message> {
    content: Element<'a, Message>,
    notice: Box<dyn Fn(f32) -> String + 'a>,
    on_end: Option<Box<dyn Fn() -> Message + 'a>>,
}

/// The outermost scrollable's reach.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reach {
    /// How much taller its content is than what it shows.
    overflow: f32,
    /// How much of that is still below.
    below: f32,
}

/// The widget's state: its content's reach, and the notice it last drew
/// with that notice's width, measured once as its words or the typography change.
#[derive(Default)]
struct State {
    reach: Reach,
    notice: std::cell::RefCell<Option<(String, u64, f32)>>,
}

#[derive(Default)]
struct ReachProbe(Option<Reach>);

impl<T> Operation<T> for ReachProbe {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        if self.0.is_none() {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        let overflow = (content_bounds.height - bounds.height).max(0.0);
        self.0.get_or_insert(Reach {
            overflow,
            below: (overflow - translation.y).max(0.0),
        });
    }
}

impl<Message> MoreBelow<'_, Message> {
    fn reach(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> Reach {
        let mut probe = ReachProbe::default();
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut probe);
        probe.0.unwrap_or_default()
    }
}

/// Whether the bottom edge of `content` is inside `viewport`.
fn ends_within(content: Rectangle, viewport: Rectangle) -> bool {
    let end = content.y + content.height;
    content.height > 0.0
        && end > viewport.y
        && end <= viewport.y + viewport.height + 0.5
        && content.intersects(&viewport)
}

/// The content's own layout within the widget's.
fn content_layout(layout: Layout<'_>) -> Layout<'_> {
    layout
        .children()
        .next()
        .expect("a laid out content")
        .with_virtual_offset(layout.virtual_offset())
}

impl<Message> Widget<Message, Theme, Renderer> for MoreBelow<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let child = &mut tree.children[0];
        let mut content = self.content.as_widget_mut().layout(child, renderer, limits);
        let mut reach = self.reach(child, Layout::new(&content), renderer);
        let mut size = content.size();
        if reach.overflow > 0.5 {
            content = self.content.as_widget_mut().layout(
                child,
                renderer,
                &limits.shrink(Size::new(0.0, notice_height())),
            );
            reach = self.reach(child, Layout::new(&content), renderer);
            size = Size::new(
                content.size().width,
                content.size().height + notice_height(),
            );
        }
        tree.state.downcast_mut::<State>().reach = reach;
        layout::Node::with_children(size, vec![content])
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            content_layout(layout),
            renderer,
            operation,
        );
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
        let content = content_layout(layout);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            content,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let reach = self.reach(&mut tree.children[0], content, renderer);
        let state = &mut tree.state.downcast_mut::<State>().reach;
        if *state != reach {
            *state = reach;
            shell.request_redraw();
        }
        // Only a frame says what is on screen. The scroll around several
        // cards can hold this one's end out of view.
        if let Some(on_end) = &self.on_end
            && matches!(
                event,
                Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
            )
            && reach.below <= 0.5
            && ends_within(content.bounds(), *viewport)
        {
            shell.publish(on_end());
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            content_layout(layout),
            cursor,
            viewport,
            renderer,
        )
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
        let content = content_layout(layout);
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            content,
            cursor,
            viewport,
        );
        let state = tree.state.downcast_ref::<State>();
        let below = state.reach.below;
        if below <= 0.5 {
            return;
        }
        let bounds = layout.bounds();
        let line = Rectangle {
            y: content.bounds().y + content.bounds().height,
            height: notice_height(),
            ..bounds
        };
        let Some(clip) = line.intersection(viewport) else {
            return;
        };
        fn notice<C>(content: C) -> Text<C> {
            Text {
                content,
                bounds: Size::new(f32::INFINITY, design::line_caption()),
                size: Pixels(design::text_caption()),
                line_height: text::LineHeight::Absolute(Pixels(design::line_caption())),
                font: cosmic::font::default(),
                align_x: text::Alignment::Left,
                align_y: alignment::Vertical::Bottom,
                shaping: text::Shaping::Advanced,
                wrapping: text::Wrapping::None,
                ellipsize: text::Ellipsize::None,
            }
        }
        let words = (self.notice)(below);
        let typography = design::typography_epoch();
        let natural = {
            let mut measured = state.notice.borrow_mut();
            match measured.as_ref() {
                Some((said, set_in, width)) if *said == words && *set_in == typography => *width,
                _ => {
                    use text::Paragraph as _;
                    let width =
                        <Renderer as text::Renderer>::Paragraph::with_text(notice(words.as_str()))
                            .min_width();
                    *measured = Some((words.clone(), typography, width));
                    width
                }
            }
        };
        crate::ui_controls::fill_faded(
            renderer,
            notice(words),
            Point::new(line.x, line.y + line.height),
            design::muted_color(theme),
            clip,
            natural,
        );
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            content_layout(layout),
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(content_layout(layout), &tree.children[0], cursor)
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            content_layout(layout),
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays a scroll of `tall` pixels out in 200, scrolled by `offset`.
    fn laid_out(tall: f32, offset: f32) -> (Size, Reach) {
        let id = Id::new("scroll");
        let mut element: Element<'_, ()> = more_below(
            cosmic::iced::widget::scrollable(widget::Space::new().width(Length::Fill).height(tall))
                .id(id.clone())
                .height(Length::Shrink),
            |below| format!("{below}"),
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                id,
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(offset),
                },
            ),
        );
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        (node.size(), tree.state.downcast_ref::<State>().reach)
    }

    #[test]
    fn the_line_takes_room_only_while_the_content_overflows() {
        let (size, reach) = laid_out(150.0, 0.0);
        assert_eq!((size.height, reach), (150.0, Reach::default()));

        let (size, reach) = laid_out(500.0, 0.0);
        let overflow = 500.0 - (200.0 - notice_height());
        assert_eq!(size.height, 200.0);
        assert_eq!(
            reach,
            Reach {
                overflow,
                below: overflow
            }
        );
        // Read to the end, it keeps its room and has nothing left to say.
        let (size, reach) = laid_out(500.0, overflow);
        assert_eq!(size.height, 200.0);
        assert_eq!((reach.overflow, reach.below), (overflow, 0.0));
    }

    #[test]
    fn the_end_is_told_only_once_it_was_scrolled_to() {
        let id = Id::new("scroll");
        let mut element = more_below_until_read(
            cosmic::iced::widget::scrollable(widget::Space::new().width(Length::Fill).height(500))
                .id(id.clone())
                .height(Length::Shrink),
            |_| String::new(),
            Some("end"),
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let size = Size::new(300.0, 200.0);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let mut told = |offset| {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::scrollable::scroll_to::<()>(
                    id.clone(),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(offset),
                    },
                ),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(cosmic::iced::window::Event::RedrawRequested(
                    std::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(size),
            );
            messages
        };
        assert!(told(0.0).is_empty());
        assert!(told(200.0).is_empty());
        assert_eq!(told(500.0), ["end"]);
    }
}
