//! A region whose owner knows when the person is on it, by pointer or
//! keyboard, and whose words a screen reader hears as they appear.
//!
//! A message that leaves by itself must not leave while someone reads it or
//! is about to press its control, and one that appears away from the keyboard
//! says nothing to a person who can't see it.

use std::borrow::Cow;

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, keyboard, mouse, touch, window};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::{
    A11yNode, A11yTree,
    accesskit::{Live, Node, Rect, Role},
};

/// What a screen reader says when an [`attended`] region's words change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement<'a> {
    pub words: Cow<'a, str>,
    /// Said at once, over what is being read, rather than after it.
    pub urgent: bool,
}

/// `content`, whose owner `on_change` tells when the pointer or the keyboard
/// comes to it and when both have gone. The owner passes back what it was
/// last told as `attended`, and hears only of a change from it. A pointer
/// that came to it stays on it until it leaves the place the content had
/// then, even as that shrinks or goes: a press may still follow. Such a place
/// takes no press from what is beneath. The region, `id`, stays in the tree
/// while there is nothing to say, so that what appears in it is a change a
/// screen reader announces.
pub fn attended<'a, Message: 'a>(
    id: Id,
    content: impl Into<Element<'a, Message>>,
    announcement: Option<Announcement<'a>>,
    attended: bool,
    on_change: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(Attended {
        id,
        content: content.into(),
        announcement,
        attended,
        on_change: Box::new(on_change),
    })
}

/// `words` for a screen reader alone, which hears them as they come or change.
/// It takes no room and, like [`attended`], stays in place without any.
pub fn said<'a, Message: 'a>(id: Id, words: Option<String>) -> Element<'a, Message> {
    Element::new(Said { id, words })
}

struct Said {
    id: Id,
    words: Option<String>,
}

impl<Message> Widget<Message, Theme, Renderer> for Said {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }
    fn layout(&mut self, _: &mut Tree, _: &Renderer, _: &layout::Limits) -> layout::Node {
        layout::Node::new(Size::ZERO)
    }
    fn draw(
        &self,
        _: &Tree,
        _: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }
    fn a11y_nodes(&self, _: Layout<'_>, _: &Tree, _: mouse::Cursor) -> A11yTree {
        let mut node = Node::new(Role::Status);
        node.set_live(Live::Polite);
        if let Some(words) = &self.words {
            node.set_label(words.as_str());
        }
        A11yTree::leaf(node, self.id.clone())
    }
}

struct Attended<'a, Message> {
    id: Id,
    content: Element<'a, Message>,
    announcement: Option<Announcement<'a>>,
    attended: bool,
    on_change: Box<dyn Fn(bool) -> Message + 'a>,
}

/// Where the content was when the pointer was last on it, until it leaves.
#[derive(Default)]
struct Place(Option<Rectangle>);

struct HoldsFocus(bool);

impl Operation for HoldsFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.0 |= state.is_focused();
    }
}

/// Whether the pointer or the keyboard may have come or gone by the time
/// `event` has been handled. A frame follows an operation that moved focus.
fn may_change(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { .. })
            | Event::Mouse(
                mouse::Event::CursorMoved { .. }
                    | mouse::Event::CursorLeft
                    | mouse::Event::ButtonPressed(_)
            )
            | Event::Touch(touch::Event::FingerPressed { .. })
            | Event::Window(window::Event::RedrawRequested(_))
    )
}

impl<Message> Widget<Message, Theme, Renderer> for Attended<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Place>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Place::default())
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
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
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
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if !may_change(event) {
            return;
        }
        let place = &mut tree.state.downcast_mut::<Place>().0;
        if cursor.is_over(layout.bounds()) {
            *place = Some(layout.bounds());
        } else {
            // Only one who was on it is still there.
            *place = place.filter(|place| self.attended && cursor.is_over(*place));
        }
        let attended = place.is_some() || {
            let mut focus = HoldsFocus(false);
            self.operate(tree, layout, renderer, &mut focus);
            focus.0
        };
        if attended != self.attended {
            shell.publish((self.on_change)(attended));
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
            layout,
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let content = self
            .content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = Node::new(Role::Status);
        node.set_live(Live::Polite);
        node.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        if let Some(announcement) = &self.announcement {
            if announcement.urgent {
                node.set_live(Live::Assertive);
            }
            node.set_label(announcement.words.as_ref());
        }
        A11yTree::node_with_child_tree(A11yNode::new(node, self.id.clone()), content)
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
            layout,
            renderer,
            destinations,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, widget::operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    fn view(announcement: Option<Announcement<'_>>, held: bool) -> Element<'_, Option<bool>> {
        let button = |id: &'static str| {
            cosmic::widget::button::text("")
                .id(Id::new(id))
                .on_press(None)
        };
        cosmic::widget::row::with_children(vec![
            attended(
                Id::new("region"),
                button("inside"),
                announcement,
                held,
                Some,
            ),
            button("outside").into(),
        ])
        .into()
    }

    #[test]
    fn the_owner_hears_when_the_pointer_or_keyboard_comes_and_goes() {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut told = |held: bool, pointer: Option<f32>, focused: Option<&'static str>| {
            let mut ui = UserInterface::build(
                view(None, held),
                Size::new(400.0, 40.0),
                Cache::new(),
                &mut renderer,
            );
            if let Some(focused) = focused {
                ui.operate(&renderer, &mut focusable::focus::<()>(Id::new(focused)));
            }
            let cursor = pointer.map_or(mouse::Cursor::Unavailable, |x| {
                mouse::Cursor::Available(cosmic::iced::Point::new(x, 4.0))
            });
            let mut published = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                cursor,
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
            published
        };
        assert_eq!(told(false, None, None), []);
        assert_eq!(told(false, Some(2.0), None), [Some(true)]);
        assert_eq!(told(true, Some(2.0), None), []);
        assert_eq!(told(false, Some(390.0), Some("outside")), []);
        assert_eq!(told(false, None, Some("inside")), [Some(true)]);
        assert_eq!(told(true, Some(390.0), Some("inside")), []);
        assert_eq!(told(true, None, None), [Some(false)]);
    }

    /// A press takes the content away, or leaves less of it: the pointer that
    /// pressed is on the region still, until it moves off that place.
    #[test]
    fn the_pointer_stays_on_what_went_from_under_it_until_it_leaves() {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut cache = Cache::new();
        let mut told = |size: (f32, f32), held: bool, x: f32| {
            let mut ui = UserInterface::build(
                attended(
                    Id::new("region"),
                    cosmic::iced::widget::Space::new()
                        .width(size.0)
                        .height(size.1),
                    None,
                    held,
                    |attended| attended,
                ),
                Size::new(400.0, 40.0),
                std::mem::take(&mut cache),
                &mut renderer,
            );
            let mut published = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                mouse::Cursor::Available(cosmic::iced::Point::new(x, 4.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut published,
            );
            cache = ui.into_cache();
            published
        };
        assert_eq!(told((200.0, 20.0), false, 150.0), [true]);
        for less in [(100.0, 20.0), (0.0, 0.0), (400.0, 0.0)] {
            assert_eq!(told(less, true, 150.0), [], "{less:?}");
            assert_eq!(told(less, true, 190.0), [], "{less:?}");
        }
        assert_eq!(told((0.0, 0.0), true, 210.0), [false]);
        assert_eq!(told((0.0, 0.0), false, 150.0), [], "it has left");
    }

    #[test]
    fn a_screen_reader_meets_the_words_in_a_live_region_that_stays() {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut region = |announcement: Option<Announcement<'static>>| {
            let ui = UserInterface::build(
                view(announcement, false),
                Size::new(400.0, 40.0),
                Cache::new(),
                &mut renderer,
            );
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let node = tree
                .root()
                .iter()
                .chain(tree.children())
                .map(|node| node.node())
                .find(|node| node.role() == Role::Status)
                .expect("the region");
            (node.label().map(str::to_owned), node.live())
        };
        assert_eq!(region(None), (None, Some(Live::Polite)));
        let said = |urgent| {
            Some(Announcement {
                words: "Couldn't rename the channel.".into(),
                urgent,
            })
        };
        let words = Some("Couldn't rename the channel.".to_owned());
        assert_eq!(region(said(false)), (words.clone(), Some(Live::Polite)));
        assert_eq!(region(said(true)), (words, Some(Live::Assertive)));
    }

    #[test]
    fn words_for_a_screen_reader_alone_take_no_room() {
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for words in [None, Some("Allow it?")] {
            let ui = UserInterface::build(
                said::<()>(Id::new("question"), words.map(str::to_owned)),
                Size::new(400.0, 40.0),
                Cache::new(),
                &mut renderer,
            );
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let [node] = tree.root().as_slice() else {
                panic!("one region");
            };
            assert_eq!(node.node().role(), Role::Status);
            assert_eq!(node.node().live(), Some(Live::Polite));
            assert_eq!(node.node().label(), words);
        }
    }
}
