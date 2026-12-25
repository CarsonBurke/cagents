//! Test helpers: a child that checks wrapper forwarding against retained
//! widget state, and the laid-out bounds of a view's focusable controls.
use cosmic::Element;
use cosmic::iced::advanced::{
    Layout, Widget, layout, mouse, renderer,
    widget::{Tree, tree},
};
use cosmic::iced::{Length, Rectangle, Size};
pub use iced_accessibility;
pub struct Probe;
impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Probe {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<iced_accessibility::Id>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(iced_accessibility::Id::unique())
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }
    fn draw(
        &self,
        _tree: &Tree,
        _renderer: &mut cosmic::Renderer,
        _theme: &cosmic::Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node =
            iced_accessibility::accesskit::Node::new(iced_accessibility::accesskit::Role::Button);
        node.set_label("Retained child");
        node.set_bounds(iced_accessibility::accesskit::Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        iced_accessibility::A11yTree::leaf(
            node,
            tree.state.downcast_ref::<iced_accessibility::Id>().clone(),
        )
    }
}

pub fn headless_renderer() -> cosmic::Renderer {
    headless_renderer_in(cosmic::iced::Font::DEFAULT)
}

/// A [`headless_renderer`] that sets text naming no font of its own in
/// `font`, which in the application is [`cosmic::font::default`].
pub fn headless_renderer_in(font: cosmic::iced::Font) -> cosmic::Renderer {
    use cosmic::iced::advanced::renderer::Headless;

    // Drawing in software waits for nothing, so this needs no Tokio runtime,
    // which a test that runs in one couldn't start.
    cosmic::iced::futures::executor::block_on(<cosmic::Renderer as Headless>::new(
        font,
        cosmic::iced::Pixels::from(16),
        Some("tiny-skia"),
    ))
    .expect("create a headless renderer")
}

/// What the Menu key publishes in `element` while its control `focused` has
/// the keyboard.
pub fn press_menu_key<Message>(
    mut element: Element<'_, Message>,
    focused: cosmic::iced::advanced::widget::Id,
) -> Vec<Message> {
    use cosmic::iced::{
        Event,
        advanced::{Shell, clipboard, widget::operation},
        keyboard::{self, Key, Location, Modifiers, key},
    };
    let renderer = headless_renderer();
    let window = Rectangle::with_size(Size::new(600.0, 400.0));
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, window.size()),
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(focused),
    );
    let menu = Key::Named(key::Named::ContextMenu);
    let mut published = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Keyboard(keyboard::Event::KeyPressed {
            key: menu.clone(),
            modified_key: menu,
            physical_key: key::Physical::Code(key::Code::ContextMenu),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut published),
        &window,
    );
    published
}

/// The bounds of each focusable control in `element`, laid out `width`
/// wide, whose id is one of `names`.
pub fn focusable_bounds<Message>(
    mut element: Element<'_, Message>,
    width: f32,
    names: &[&'static str],
) -> std::collections::HashMap<String, cosmic::iced::Rectangle> {
    use cosmic::iced::advanced::widget::{Id, Operation, operation::Focusable};
    struct Controls<'a> {
        names: &'a [&'static str],
        found: std::collections::HashMap<String, cosmic::iced::Rectangle>,
    }
    impl Operation for Controls<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: cosmic::iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            for name in self.names {
                if id == Some(&Id::new(*name)) {
                    self.found.insert((*name).to_owned(), bounds);
                }
            }
        }
    }
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(width, 2000.0),
        ),
    );
    let mut controls = Controls {
        names,
        found: std::collections::HashMap::new(),
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
    controls.found
}

/// Each named control in `element`'s accessibility tree, laid out `width`
/// wide, with the bounds it reports: every node but text, images and groups.
pub fn control_bounds<Message>(
    element: Element<'_, Message>,
    width: f32,
) -> Vec<(String, cosmic::iced::Rectangle)> {
    named_controls(element, width)
        .into_iter()
        .map(|control| (control.name, control.bounds))
        .collect()
}

/// What a press at the end of the field named `name` in `view` asks for,
/// where [`clear`](super::field::clear) stands when the field has one.
///
/// A field doesn't list the controls inside it among the named ones, so the
/// press goes by position.
pub fn press_field_end<'a, Message: 'a>(
    view: impl Fn() -> Element<'a, Message>,
    name: &str,
) -> Vec<Message> {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point};

    let bounds = control_bounds(view(), 900.0)
        .into_iter()
        .find_map(|(control, bounds)| (control == name).then_some(bounds))
        .expect("the view has the field");
    // Within the inset of the edge, and half the control's own width in.
    let at = Point::new(
        bounds.x + bounds.width - crate::design::list::INSET - 9.0,
        bounds.center_y(),
    );
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        view(),
        Size::new(900.0, 2000.0),
        Cache::new(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(at),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

struct NamedControl {
    name: String,
    bounds: Rectangle,
    /// A text field, which scrolls its text in whatever width it is given.
    field: bool,
}

fn named_controls<Message>(mut element: Element<'_, Message>, width: f32) -> Vec<NamedControl> {
    use iced_accessibility::accesskit::Role;
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        .filter(|node| {
            !matches!(
                node.role(),
                Role::Label | Role::Paragraph | Role::Image | Role::GenericContainer | Role::Group
            )
        })
        .filter_map(|node| {
            let bounds = node.bounds()?;
            Some(NamedControl {
                name: node.label()?.to_owned(),
                bounds: Rectangle::new(
                    cosmic::iced::Point::new(bounds.x0 as f32, bounds.y0 as f32),
                    Size::new(
                        (bounds.x1 - bounds.x0) as f32,
                        (bounds.y1 - bounds.y0) as f32,
                    ),
                ),
                field: node.role() == Role::TextInput,
            })
        })
        .collect()
}

/// Asserts that each named control `view` lays out in a pane of each of
/// `widths` lies inside the pane, overlapping no other, at the size it has
/// `wide` wide, though a text field may be narrower, and returns the
/// controls' names `wide`.
pub fn assert_controls_whole<'a, Message: 'a>(
    view: impl Fn() -> Element<'a, Message>,
    wide: f32,
    widths: &[f32],
) -> Vec<String> {
    assert_controls_whole_at(|_| view(), wide, widths)
}

/// [`assert_controls_whole`] for a view drawn for the pane's width, such as
/// a header that names a command in a tooltip rather than a label when
/// narrow: what each control is at a width is compared with the same view
/// laid out `wide`.
pub fn assert_controls_whole_at<'a, Message: 'a>(
    view: impl Fn(f32) -> Element<'a, Message>,
    wide: f32,
    widths: &[f32],
) -> Vec<String> {
    for width in widths {
        let whole = named_controls(view(*width), wide);
        let laid = named_controls(view(*width), *width);
        for (index, NamedControl { name, bounds, .. }) in laid.iter().enumerate() {
            for other in &laid[index + 1..] {
                let overlap = bounds
                    .intersection(&other.bounds)
                    .map_or(0.0, |shared| shared.width * shared.height);
                assert!(
                    overlap < 1.0,
                    "{width}: {name} {bounds:?} overlaps {} {:?}",
                    other.name,
                    other.bounds
                );
            }
        }
        assert_eq!(names_of(&laid), names_of(&whole), "{width}");
        for (
            NamedControl {
                name,
                bounds,
                field,
            },
            whole,
        ) in laid.iter().zip(&whole)
        {
            let whole = whole.bounds;
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
                "{width}: {name} leaves the pane: {bounds:?}"
            );
            assert!(
                (*field || (bounds.width - whole.width).abs() < 0.5)
                    && (bounds.height - whole.height).abs() < 0.5,
                "{width}: {name} is cut to {bounds:?} from {whole:?}"
            );
        }
    }
    names_of(&named_controls(view(wide), wide))
}

fn names_of(controls: &[NamedControl]) -> Vec<String> {
    controls
        .iter()
        .map(|control| control.name.clone())
        .collect()
}

/// Whether `task` puts the keyboard inside the container `scope` of `view`,
/// drawn with its overlays as the window draws it, and nowhere else.
pub fn keyboard_enters<Message: 'static, T: Send + 'static>(
    view: Element<'_, Message>,
    task: cosmic::iced::Task<T>,
    scope: &cosmic::widget::Id,
) -> bool {
    use cosmic::iced::advanced::widget::{Id, Operation, operation};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use cosmic::iced::runtime::{Action, UserInterface, task, user_interface::Cache};

    struct Find<'a> {
        scope: &'a Id,
        entering: bool,
        inside: bool,
        found: Vec<bool>,
    }
    impl Operation for Find<'_> {
        fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
            self.entering = id == Some(self.scope);
        }
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            let outer = self.inside;
            self.inside |= std::mem::take(&mut self.entering);
            visit(self);
            self.inside = outer;
        }
        fn focusable(
            &mut self,
            _id: Option<&Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.found.push(self.inside);
            }
        }
    }

    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        view,
        Size::new(1_200.0, 1_000.0),
        Cache::new(),
        &mut renderer,
    );
    if let Some(mut stream) = task::into_stream(task) {
        while let Some(Some(action)) = stream.next().now_or_never() {
            let Action::Widget(mut operation) = action else {
                continue;
            };
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    }
    let mut find = Find {
        scope,
        entering: false,
        inside: false,
        found: Vec::new(),
    };
    ui.operate(&renderer, &mut find);
    find.found == [true]
}

/// The name of the button with the keyboard once `task` has run over `view`,
/// drawn as the window draws it, if one has it. The button named `held` had
/// it before. A button is found by where it is, so not in a scrolled view.
pub fn keyboard_after<'a, Message: 'a, T: Send + 'static>(
    view: Element<'a, Message>,
    held: Option<&str>,
    task: cosmic::iced::Task<T>,
) -> Option<String> {
    use cosmic::iced::advanced::widget::{Id, Operation, operation};
    use cosmic::iced::futures::{FutureExt, StreamExt};
    use cosmic::iced::runtime::{Action, UserInterface, task, user_interface::Cache};
    use iced_accessibility::accesskit::Role;

    /// A node's far edges are sums, so its size may be a rounding off.
    fn same_place(node: &Rectangle, control: &Rectangle) -> bool {
        node.position() == control.position() && (node.width - control.width).abs() < 0.5
    }

    /// Focuses what is at `take`, if anything is to be, and finds what then
    /// has the keyboard.
    struct Keyboard {
        take: Option<Rectangle>,
        at: Option<Rectangle>,
    }
    impl Operation for Keyboard {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _id: Option<&Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if self.take.is_some_and(|take| same_place(&take, &bounds)) {
                state.focus();
            }
            if state.is_focused() {
                self.at = Some(bounds);
            }
        }
    }

    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        view,
        Size::new(1_200.0, 1_000.0),
        Cache::new(),
        &mut renderer,
    );
    let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let buttons: Vec<(String, Rectangle)> = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        .filter(|node| node.role() == Role::Button)
        .filter_map(|node| {
            let bounds = node.bounds()?;
            let (x, y) = (bounds.x0 as f32, bounds.y0 as f32);
            let size = Size::new(bounds.x1 as f32 - x, bounds.y1 as f32 - y);
            let at = Rectangle::new(cosmic::iced::Point::new(x, y), size);
            Some((node.label()?.to_owned(), at))
        })
        .collect();
    if let Some(held) = held {
        let (_, bounds) = buttons
            .iter()
            .find(|(name, _)| name == held)
            .unwrap_or_else(|| panic!("{held} is drawn: {buttons:?}"));
        let mut keyboard = Keyboard {
            take: Some(*bounds),
            at: None,
        };
        ui.operate(&renderer, &mut keyboard);
        assert!(keyboard.at.is_some(), "{held} takes the keyboard");
    }
    if let Some(mut stream) = task::into_stream(task) {
        while let Some(Some(action)) = stream.next().now_or_never() {
            let Action::Widget(mut operation) = action else {
                continue;
            };
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    }
    let mut keyboard = Keyboard {
        take: None,
        at: None,
    };
    ui.operate(&renderer, &mut keyboard);
    let at = keyboard.at?;
    buttons
        .into_iter()
        .find(|(_, bounds)| same_place(bounds, &at))
        .map(|(name, _)| name)
}
