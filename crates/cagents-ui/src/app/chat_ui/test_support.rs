//! Fixtures shared by the chat pane's tests.
use super::*;

/// Mounts `live` in `app`'s focused card, as the app holds a chat it
/// opened there, and returns the target it is mounted at.
pub(super) fn mount_focused(app: &mut Cagents, mut live: Runtime) -> Target {
    let mut target = live.target;
    target.card = app.workspace.focused().unwrap();
    live.target = target;
    app.card_state_mut(target.card).unwrap().kind = CardKind::Chat(live.session.clone());
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(live)));
    target
}

/// A prepared live chat of `items`, mounted in the focused card of a fresh
/// test app.
pub(super) fn mounted_chat(items: &[chat::Item]) -> (Cagents, Target, Arc<ClientHandle>) {
    let (live, handle) = view::prepared_runtime_for_test(items);
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let target = mount_focused(&mut app, live);
    (app, target, handle)
}

/// `key` pressed alone, from the physical key `code`.
pub(super) fn coded_key(key: keyboard::key::Named, code: keyboard::key::Code) -> keyboard::Event {
    keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modified_key: keyboard::Key::Named(key),
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }
}

/// A finished, untimed text message `id` from `role`.
pub(super) fn said(id: &str, role: chat::Role, text: impl Into<String>) -> chat::Item {
    chat::Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        at: None,
        started_at: None,
    }
}

/// Every node of `tree`, its roots first.
pub(in crate::app) fn a11y_nodes(
    tree: &iced_accessibility::A11yTree,
) -> impl Iterator<Item = &iced_accessibility::A11yNode> {
    tree.root().iter().chain(tree.children())
}

/// Shows the chat at `target`, and answers the read made for that with
/// `snapshot`: the pane has the conversation as it is.
pub(super) fn catch_up(app: &mut Cagents, target: Target, mut snapshot: Snapshot) {
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.show(true);
    snapshot.generation += 1;
    runtime
        .handle()
        .unwrap()
        .deliver_snapshot_for_test(snapshot);
    runtime.refresh();
}

/// [`catch_up`] with a chat that nothing happened to.
pub(super) fn bring_in_sight(app: &mut Cagents, target: Target) {
    let runtime = app.chat_runtime(target).unwrap();
    let latest = (*runtime.handle().unwrap().snapshot()).clone();
    catch_up(app, target, latest);
}

/// What the chat in `card` has for a screen reader to say, beyond what it
/// draws.
pub(super) fn announced(app: &Cagents, card: CardId) -> Vec<String> {
    let mut chat = app.chat_view(card);
    let renderer = crate::app::tests::headless_renderer();
    let (tree, node) = laid_out(&mut chat, &renderer, iced::Size::new(900.0, 980.0));
    let nodes = chat.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    a11y_nodes(&nodes)
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == iced_accessibility::accesskit::Role::Status)
        .filter_map(|node| node.label().map(str::to_owned))
        .collect()
}

/// Where the button labelled `label` in `tree` is.
pub(in crate::app) fn button_bounds(
    tree: &iced_accessibility::A11yTree,
    label: &str,
) -> Option<iced_accessibility::accesskit::Rect> {
    a11y_nodes(tree)
        .map(iced_accessibility::A11yNode::node)
        .find(|node| {
            node.role() == iced_accessibility::accesskit::Role::Button
                && node.label() == Some(label)
        })?
        .bounds()
}

/// The centre of an accessibility node's `bounds`.
pub(in crate::app) fn centre(bounds: iced_accessibility::accesskit::Rect) -> iced::Point {
    iced::Point::new(
        ((bounds.x0 + bounds.x1) / 2.0) as f32,
        ((bounds.y0 + bounds.y1) / 2.0) as f32,
    )
}

/// Presses and releases the left button at `cursor` over `element`, laid
/// out at `layout`, adding what it publishes to `messages`.
pub(in crate::app) fn click(
    element: &mut Element<'_, Message>,
    tree: &mut iced::advanced::widget::Tree,
    layout: iced::advanced::Layout<'_>,
    renderer: &cosmic::Renderer,
    cursor: iced::mouse::Cursor,
    viewport: &iced::Rectangle,
    messages: &mut Vec<Message>,
) {
    for event in [
        iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left),
        iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left),
    ] {
        element.as_widget_mut().update(
            tree,
            &iced::Event::Mouse(event),
            layout,
            cursor,
            renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(messages),
            viewport,
        );
    }
}

/// Collects each text an element draws.
#[derive(Default)]
pub(super) struct Texts(pub(super) Vec<String>);

impl iced::advanced::widget::Operation for Texts {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
        self.0.push(text.to_owned());
    }
}

/// Collects the plain text of each text, selectable prose and selectable
/// Markdown an element draws, in the order it draws them.
#[derive(Default)]
pub(super) struct TextsAndProse(pub(super) Vec<String>);

impl iced::advanced::widget::Operation for TextsAndProse {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
        self.0.push(text.to_owned());
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_mut::<selectable_prose::State>() {
            self.0.push(prose.plain.to_string());
        } else if let Some(text) = state.downcast_ref::<crate::text_selection::Selectable>() {
            self.0.push(text.plain().to_owned());
        }
    }
}

/// Collects each text an element draws, with where it lands.
#[derive(Default)]
pub(super) struct PlacedTexts(pub(super) Vec<(String, iced::Rectangle)>);

impl iced::advanced::widget::Operation for PlacedTexts {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
        self.0.push((text.to_owned(), bounds));
    }
}

/// Collects the plain text of each selectable prose an element draws.
#[derive(Default)]
pub(super) struct Prose(pub(super) Vec<String>);

impl iced::advanced::widget::Operation for Prose {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_mut::<selectable_prose::State>() {
            self.0.push(prose.plain.to_string());
        }
    }
}

/// Collects the plain text of each selectable prose an element draws, with
/// where it lands.
#[derive(Default)]
pub(super) struct PlacedProse(pub(super) Vec<(String, iced::Rectangle)>);

impl iced::advanced::widget::Operation for PlacedProse {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        bounds: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_mut::<selectable_prose::State>() {
            self.0.push((prose.plain.to_string(), bounds));
        }
    }
}

/// Lays `element` out within `size` on a new tree.
pub(in crate::app) fn laid_out(
    element: &mut Element<'_, Message>,
    renderer: &cosmic::Renderer,
    size: iced::Size,
) -> (iced::advanced::widget::Tree, iced::advanced::layout::Node) {
    let mut tree = iced::advanced::widget::Tree::new(&*element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &iced::advanced::layout::Limits::new(iced::Size::ZERO, size),
    );
    (tree, node)
}

/// Runs `operation` over `element` laid out as `node`, and returns it.
pub(super) fn operated<O: iced::advanced::widget::Operation>(
    element: &mut Element<'_, Message>,
    tree: &mut iced::advanced::widget::Tree,
    node: &iced::advanced::layout::Node,
    renderer: &cosmic::Renderer,
    mut operation: O,
) -> O {
    element.as_widget_mut().operate(
        tree,
        iced::advanced::Layout::new(node),
        renderer,
        &mut operation,
    );
    operation
}

/// The focus ring of each text Tab stops on in `element`, laid out within
/// `size`, and the content of the scroll area around it, in reading order.
pub(super) fn text_rings(
    element: &mut Element<'_, Message>,
    size: iced::Size,
) -> Vec<(iced::Rectangle, iced::Rectangle)> {
    use iced::advanced::widget::{Id, Operation, operation};

    /// How far out of its text a ring is drawn: `FOCUS_RING_GAP` in
    /// `vendor/libcosmic/src/widget/selectable_text.rs`.
    const RING: f32 = 3.0;

    #[derive(Default)]
    struct Rings {
        /// The content of the scroll area being walked.
        content: Option<iced::Rectangle>,
        /// That of the one about to be.
        next: Option<iced::Rectangle>,
        found: Vec<(iced::Rectangle, iced::Rectangle)>,
    }
    impl Operation for Rings {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            let around = self.content;
            self.content = self.next.take().or(around);
            visit(self);
            self.content = around;
        }
        fn scrollable(
            &mut self,
            _id: Option<&Id>,
            _bounds: iced::Rectangle,
            content_bounds: iced::Rectangle,
            _translation: iced::Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.next = Some(content_bounds);
        }
        fn focusable(
            &mut self,
            _id: Option<&Id>,
            bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focus_stop()
                && !state.is_control()
                && let Some(content) = self.content
            {
                self.found.push((bounds.expand(RING), content));
            }
        }
    }

    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(element, &renderer, size);
    operated(element, &mut tree, &node, &renderer, Rings::default()).found
}

/// Each text `element` draws when laid out within `size`.
pub(in crate::app) fn texts(element: &mut Element<'_, Message>, size: iced::Size) -> Vec<String> {
    let renderer = crate::app::tests::headless_renderer();
    let (mut tree, node) = laid_out(element, &renderer, size);
    operated(element, &mut tree, &node, &renderer, Texts::default()).0
}
