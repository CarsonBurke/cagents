//! Editable leaf semantics around the existing COSMIC input. Normal input,
//! shaping, IME, clipboard and context menus remain owned by that widget.
mod editor;
#[cfg(any(test, feature = "test-support"))]
pub use editor::padding_fade_geometry;
pub use editor::{InlineChip, TextEditor};

use std::{borrow::Cow, cell::Cell, rc::Rc};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Padding, Pixels, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme, widget};
use iced_accessibility::{
    A11yId, A11yNode, A11yTree, IdEq,
    accesskit::{Action, ActionData, Node, NodeId, Rect, Role, TextPosition, TextSelection},
};
use unicode_segmentation::UnicodeSegmentation;

pub struct TextInput<'a, Message> {
    inner: widget::TextInput<'a, Message>,
    value: Cow<'a, str>,
    name: Cow<'a, str>,
    id: Option<Id>,
    secret: bool,
    private: bool,
    on_input: Option<Rc<dyn Fn(String) -> Message + 'a>>,
    on_focus: Option<Message>,
    combobox: Option<Combobox>,
    fresh_enter: bool,
    keeps_lines: bool,
}

/// What a field that keeps focus while its keys move a highlight says of
/// the list it highlights in: see [`TextInput::combobox`] and
/// [`TextEditor::suggestions`].
struct Combobox {
    listbox: Id,
    active: Option<Id>,
    expanded: bool,
}

struct State {
    id: Id,
    explicit_id: Option<Id>,
    name: String,
    run_id: Id,
    last_focused: Cell<bool>,
    /// The typography the native input last shaped its value in.
    typography: u64,
}
impl State {
    fn new(id: Option<Id>, name: &str) -> Self {
        Self {
            id: id.clone().unwrap_or_else(Id::unique),
            explicit_id: id,
            name: name.into(),
            run_id: Id::unique(),
            last_focused: Cell::new(false),
            typography: crate::design::typography_epoch(),
        }
    }
    fn bind(&mut self, id: Option<Id>, name: &str) {
        let same_id = match (&self.explicit_id, &id) {
            (Some(a), Some(b)) => IdEq::eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_id || (id.is_none() && self.name != name) {
            *self = Self::new(id, name);
        } else {
            self.name = name.into();
        }
    }
    fn run_node_id(&self) -> NodeId {
        A11yId::from(self.run_id.clone()).into()
    }
    fn owns(&self, id: &Id) -> bool {
        IdEq::eq(id, &self.id) || IdEq::eq(id, &self.run_id)
    }
}

impl<'a, Message: Clone + 'static> TextInput<'a, Message> {
    pub fn new(name: impl Into<Cow<'a, str>>, value: impl Into<Cow<'a, str>>) -> Self {
        let name = name.into();
        let value = value.into();
        Self {
            // The renderer's own default stays the one the window opened with.
            inner: widget::text_input(name.clone(), value.clone())
                .font(crate::design::interface_font()),
            value,
            name,
            id: None,
            secret: false,
            private: false,
            on_input: None,
            on_focus: None,
            combobox: None,
            fresh_enter: false,
            keeps_lines: false,
        }
    }
    /// For a value that may be of several lines, such as a script, though one
    /// shows: pasting keeps its line breaks and tabs, which it leaves out
    /// otherwise.
    pub fn keeps_lines(mut self) -> Self {
        self.inner = self.inner.keeps_lines();
        self.keeps_lines = true;
        self
    }
    /// What of `value` goes in for a screen reader.
    fn given(&self, value: &str) -> String {
        let line = |ch| self.keeps_lines && matches!(ch, '\n' | '\t');
        value
            .chars()
            .filter(|ch| !ch.is_control() || line(*ch))
            .collect()
    }
    /// The search field of a picker that keeps keyboard focus while its
    /// keys move a highlight through the results in `listbox`: it reads as
    /// an editable combo box whose active descendant is `active`, the
    /// highlighted result's control, so a screen reader announces each
    /// result the highlight moves to. See [`super::listbox`].
    pub fn combobox(mut self, listbox: Id, active: Option<Id>) -> Self {
        self.combobox = Some(Combobox {
            listbox,
            active,
            expanded: true,
        });
        self
    }
    /// Like [`Self::combobox`], for an editable combo box whose popup list can
    /// be collapsed or expanded: announces `expanded` on the combo box node,
    /// and names `listbox` and `active` while `expanded` is true.
    pub fn combobox_expanded(mut self, listbox: Id, active: Option<Id>, expanded: bool) -> Self {
        self.combobox = Some(Combobox {
            listbox,
            active,
            expanded,
        });
        self
    }
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = name.into();
        self
    }
    pub fn id(mut self, id: Id) -> Self {
        self.inner = self.inner.id(id.clone());
        self.id = Some(id);
        self
    }
    /// A sensitive value is omitted entirely, including length and offsets.
    pub fn private(mut self) -> Self {
        self.private = true;
        self
    }
    pub fn secure(mut self, secure: bool) -> Self {
        self.secret = secure;
        if secure {
            self.inner = self.inner.password();
        }
        self
    }
    pub fn on_input(mut self, callback: impl Fn(String) -> Message + 'a) -> Self {
        let callback: Rc<dyn Fn(String) -> Message + 'a> = Rc::new(callback);
        let input = callback.clone();
        self.inner = self.inner.on_input(move |value| input(value));
        self.on_input = Some(callback);
        self
    }
    pub fn on_input_maybe(self, callback: Option<impl Fn(String) -> Message + 'a>) -> Self {
        if let Some(callback) = callback {
            self.on_input(callback)
        } else {
            self
        }
    }
    pub fn on_submit(mut self, callback: impl Fn(String) -> Message + 'a) -> Self {
        self.inner = self.inner.on_submit(callback);
        self
    }
    pub fn on_submit_maybe(self, callback: Option<impl Fn(String) -> Message + 'a>) -> Self {
        if let Some(callback) = callback {
            self.on_submit(callback)
        } else {
            self
        }
    }
    /// Submits on an Enter pressed for it and not on the repeats of one held
    /// down, which may have been pressed for something else: for a form whose
    /// submission can't be taken back.
    pub fn submit_on_fresh_enter(mut self) -> Self {
        self.fresh_enter = true;
        self
    }
    pub fn on_focus(mut self, message: Message) -> Self {
        self.inner = self.inner.on_focus(message.clone());
        self.on_focus = Some(message);
        self
    }
    pub fn on_unfocus(mut self, message: Message) -> Self {
        self.inner = self.inner.on_unfocus(message);
        self
    }
    pub fn error(mut self, error: impl Into<Cow<'a, str>>) -> Self {
        self.inner = self.inner.error(error);
        self
    }
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.inner = self.inner.width(width);
        self
    }
    pub fn padding(mut self, padding: impl Into<Padding>) -> Self {
        self.inner = self.inner.padding(padding);
        self
    }
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.inner = self.inner.size(size);
        self
    }
    pub fn line_height(
        mut self,
        line_height: impl Into<cosmic::iced::widget::text::LineHeight>,
    ) -> Self {
        self.inner = self.inner.line_height(line_height);
        self
    }
    pub fn style(mut self, style: impl Into<cosmic::theme::TextInput>) -> Self {
        self.inner = self.inner.style(style);
        self
    }
    pub fn leading_icon(mut self, icon: Element<'a, Message>) -> Self {
        self.inner = self.inner.leading_icon(icon);
        self
    }
    pub fn trailing_icon(mut self, icon: Element<'a, Message>) -> Self {
        self.inner = self.inner.trailing_icon(icon);
        self
    }
}

/// AccessKit indices count the declared characters, not bytes. Keep grapheme
/// boundaries together, including combining sequences and emoji. An unusually
/// long grapheme is split at UTF-8 boundaries because lengths are u8.
fn character_lengths(text: &str) -> Vec<u8> {
    let mut lengths = Vec::new();
    for grapheme in text.graphemes(true) {
        if let Ok(length) = u8::try_from(grapheme.len()) {
            lengths.push(length);
        } else {
            lengths.extend(grapheme.chars().map(|ch| ch.len_utf8() as u8));
        }
    }
    lengths
}
fn position_to_byte(text: &str, index: usize) -> Option<usize> {
    let lengths = character_lengths(text);
    (index <= lengths.len()).then(|| lengths[..index].iter().map(|n| usize::from(*n)).sum())
}
fn grapheme_to_character(text: &str, grapheme: usize) -> usize {
    let end = text
        .grapheme_indices(true)
        .nth(grapheme)
        .map_or(text.len(), |(offset, _)| offset);
    character_lengths(&text[..end]).len()
}
fn character_to_grapheme(text: &str, index: usize) -> Option<usize> {
    let offset = position_to_byte(text, index)?;
    if offset == text.len() {
        return Some(text.graphemes(true).count());
    }
    text.grapheme_indices(true)
        .position(|(byte, _)| byte == offset)
}
/// Whether `event` is a repeat of an Enter that is held down.
fn is_repeated_enter(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, Key, key::Named};
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            repeat: true,
            ..
        })
    )
}
fn bounds(rect: Rectangle) -> Rect {
    Rect::new(
        rect.x.into(),
        rect.y.into(),
        (rect.x + rect.width).into(),
        (rect.y + rect.height).into(),
    )
}

impl<Message: Clone + 'static> Widget<Message, Theme, Renderer> for TextInput<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::new(self.id.clone(), &self.name))
    }
    fn children(&self) -> Vec<Tree> {
        let mut child = Tree::new(&self.inner as &dyn Widget<Message, Theme, Renderer>);
        child
            .state
            .downcast_mut::<widget::text_input::State>()
            .tracked_value = widget::text_input::value::Value::new(&self.value);
        vec![child]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        let previous_id = state.id.clone();
        state.bind(self.id.clone(), &self.name);
        self.inner.set_id(state.id.clone());
        if IdEq::eq(&previous_id, &state.id) {
            tree.children[0].diff(&mut self.inner as &mut dyn Widget<Message, Theme, Renderer>);
        } else {
            // The old input may still be waiting for a clipboard reply.
            tree.children = self.children();
        }
        let typography = crate::design::typography_epoch();
        let state = tree.state.downcast_mut::<State>();
        if state.typography != typography {
            state.typography = typography;
            // It shapes its value again only as the words change, and places
            // the caret by what it shaped.
            tree.children[0]
                .state
                .downcast_mut::<widget::text_input::State>()
                .dirty = true;
        }
        if !tree.children[0]
            .state
            .downcast_ref::<widget::text_input::State>()
            .is_focused()
        {
            tree.state.downcast_ref::<State>().last_focused.set(false);
        }
    }
    fn id(&self) -> Option<Id> {
        // Only the native input owns the runtime's named state. Giving this
        // decorator the same ID mounts two states under one cache key.
        None
    }
    fn set_id(&mut self, id: Id) {
        self.inner.set_id(id.clone());
        self.id = Some(id);
    }
    fn size(&self) -> Size<Length> {
        Widget::size(&self.inner)
    }
    fn size_hint(&self) -> Size<Length> {
        Widget::size_hint(&self.inner)
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        rectangles: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.inner
            .drag_destinations(&tree.children[0], layout, renderer, rectangles);
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.inner
            .set_id(tree.state.downcast_ref::<State>().id.clone());
        self.inner.layout(&mut tree.children[0], renderer, limits)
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
        Widget::draw(
            &self.inner,
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.inner
            .mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.inner
            .operate(&mut tree.children[0], layout, renderer, operation);
        // Winit applies the focus operation before delivering the A11y event.
        // Retain the pending transition until that event, but retire a blur
        // immediately so re-entry can notify the app again.
        if !tree.children[0]
            .state
            .downcast_ref::<widget::text_input::State>()
            .is_focused()
        {
            tree.state.downcast_ref::<State>().last_focused.set(false);
        }
    }
    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.inner.overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        use widget::text_input::cursor;
        let menu = self
            .inner
            .open_menu_nodes(&tree.children[0], Vector::ZERO - layout.virtual_offset());
        let own = tree.state.downcast_ref::<State>();
        let state = tree.children[0]
            .state
            .downcast_ref::<widget::text_input::State>();
        let mut node = Node::new(if self.secret {
            Role::PasswordInput
        } else if self.combobox.is_some() {
            Role::EditableComboBox
        } else {
            Role::TextInput
        });
        if let Some(Combobox {
            listbox,
            active,
            expanded,
        }) = &self.combobox
        {
            node.set_expanded(*expanded);
            if *expanded {
                node.set_controls(vec![A11yId::from(listbox.clone()).into()]);
                if let Some(active) = active {
                    node.set_active_descendant(A11yId::from(active.clone()).into());
                }
            }
        }
        node.set_label(self.name.as_ref());
        node.set_bounds(bounds(layout.bounds() - layout.virtual_offset()));
        if self.on_input.is_none() {
            node.set_disabled();
            node.set_read_only();
        } else {
            node.add_action(Action::Focus);
            node.add_action(Action::SetValue);
            if !self.private {
                node.add_action(Action::ReplaceSelectedText);
                node.add_action(Action::SetTextSelection);
            }
        }
        if self.private {
            let field = A11yTree::leaf(node, own.id.clone());
            return A11yTree::join([field, menu].into_iter());
        }
        let text = state.tracked_value.to_string();
        let (anchor, focus) = match state.cursor().state(&state.tracked_value) {
            cursor::State::Index(index) => (index, index),
            cursor::State::Selection { start, end } => (start, end),
        };
        // A secret never reaches any accessibility property or child, even
        // when the caller opts to reveal its visual representation elsewhere.
        let exposed = if self.secret {
            "•".repeat(text.graphemes(true).count())
        } else {
            text.clone()
        };
        let anchor = if self.secret {
            anchor
        } else {
            grapheme_to_character(&text, anchor)
        };
        let focus = if self.secret {
            focus
        } else {
            grapheme_to_character(&text, focus)
        };
        node.set_value(exposed.clone());
        node.set_text_selection(TextSelection {
            anchor: TextPosition {
                node: own.run_node_id(),
                character_index: anchor,
            },
            focus: TextPosition {
                node: own.run_node_id(),
                character_index: focus,
            },
        });
        let mut run = Node::new(Role::TextRun);
        run.set_value(exposed.clone());
        run.set_character_lengths(character_lengths(&exposed));
        run.set_bounds(bounds(layout.bounds() - layout.virtual_offset()));
        let field = A11yTree::node_with_child_tree(
            A11yNode::new(node, own.id.clone()),
            A11yTree::leaf(run, own.run_id.clone()),
        );
        A11yTree::join([field, menu].into_iter())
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
        if let Event::A11y(id, request) = event {
            let own = tree.state.downcast_ref::<State>();
            if own.owns(id) {
                if let Some(callback) = &self.on_input {
                    let state = tree.children[0]
                        .state
                        .downcast_mut::<widget::text_input::State>();
                    match (&request.action, &request.data) {
                        (Action::Focus, _) => {
                            state.focus();
                            if !own.last_focused.replace(true)
                                && let Some(message) = &self.on_focus
                            {
                                shell.publish(message.clone());
                            }
                        }
                        (
                            Action::SetTextSelection,
                            Some(ActionData::SetTextSelection(selection)),
                        ) if !self.private
                            && selection.anchor.node == own.run_node_id()
                            && selection.focus.node == own.run_node_id() =>
                        {
                            let text = state.tracked_value.to_string();
                            let convert = |index| {
                                if self.secret {
                                    (index <= text.graphemes(true).count()).then_some(index)
                                } else {
                                    character_to_grapheme(&text, index)
                                }
                            };
                            if let (Some(start), Some(end)) = (
                                convert(selection.anchor.character_index),
                                convert(selection.focus.character_index),
                            ) {
                                state.select_range(start, end);
                            }
                        }
                        (Action::SetValue, Some(ActionData::Value(value))) => {
                            state.select_all();
                            let result = state.paste_text(&self.given(value));
                            shell.publish(callback(result));
                            shell.invalidate_layout();
                        }
                        (Action::ReplaceSelectedText, Some(ActionData::Value(value)))
                            if !self.private =>
                        {
                            let result = state.paste_text(&self.given(value));
                            shell.publish(callback(result));
                            shell.invalidate_layout();
                        }
                        _ => {}
                    }
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }
        if self.fresh_enter
            && !shell.is_event_captured()
            && is_repeated_enter(event)
            && tree.children[0]
                .state
                .downcast_ref::<widget::text_input::State>()
                .is_focused()
        {
            shell.capture_event();
            return;
        }
        if crate::input_trace::resizes_beside(event, layout.bounds(), cursor) {
            return;
        }
        self.inner.update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        tree.state.downcast_ref::<State>().last_focused.set(
            tree.children[0]
                .state
                .downcast_ref::<widget::text_input::State>()
                .is_focused(),
        );
    }
}
impl<'a, Message: Clone + 'static> From<TextInput<'a, Message>> for Element<'a, Message> {
    fn from(input: TextInput<'a, Message>) -> Self {
        Element::new(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::clipboard;
    use iced_accessibility::accesskit::{ActionRequest, TreeId};

    type PasteReply = Box<dyn FnOnce(Option<String>) + Send>;

    #[derive(Default)]
    struct DeferredClipboard(std::cell::RefCell<Option<PasteReply>>);

    impl DeferredClipboard {
        fn reply(&mut self, text: &str) {
            self.0.get_mut().take().unwrap()(Some(text.to_owned()));
        }
    }

    impl Clipboard for DeferredClipboard {
        fn read_text(&self, kind: clipboard::Kind, reply: PasteReply) {
            assert_eq!(kind, clipboard::Kind::Standard);
            assert!(self.0.replace(Some(reply)).is_none());
        }

        fn write(&mut self, _kind: clipboard::Kind, _contents: String) {}
    }

    fn dispatch(
        input: &mut TextInput<'_, String>,
        tree: &mut Tree,
        renderer: &Renderer,
        layout: Layout<'_>,
        action: Action,
        data: Option<ActionData>,
    ) -> Vec<String> {
        let id = tree.state.downcast_ref::<State>().id.clone();
        let mut messages = Vec::new();
        input.update(
            tree,
            &Event::A11y(
                id.clone(),
                ActionRequest {
                    action,
                    target_tree: TreeId::ROOT,
                    target_node: A11yId::from(id).into(),
                    data,
                },
            ),
            layout,
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &layout.bounds(),
        );
        messages
    }

    #[test]
    fn paste_waits_for_the_clipboard_and_discards_reads_after_blur() {
        use cosmic::iced::{keyboard, window};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut field = TextInput::new("Search settings", "find ").on_input(|value| value);
        let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
        let node = field.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 60.0)),
        );
        let layout = Layout::new(&node);
        let mut clipboard = DeferredClipboard::default();
        let send = |field: &mut TextInput<'_, String>,
                    tree: &mut Tree,
                    clipboard: &mut DeferredClipboard,
                    event: Event| {
            let mut messages = Vec::new();
            field.update(
                tree,
                &event,
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                clipboard,
                &mut Shell::new(&mut messages),
                &layout.bounds(),
            );
            messages
        };
        let paste = || {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("v".into()),
                modified_key: keyboard::Key::Character("v".into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyV),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::COMMAND,
                text: None,
                repeat: false,
            })
        };
        let redraw = || Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));

        dispatch(
            &mut field,
            &mut tree,
            &renderer,
            layout,
            Action::Focus,
            None,
        );
        assert!(send(&mut field, &mut tree, &mut clipboard, paste()).is_empty());
        assert!(send(&mut field, &mut tree, &mut clipboard, redraw()).is_empty());
        clipboard.reply("résumé\n⚙");
        assert_eq!(
            send(&mut field, &mut tree, &mut clipboard, redraw()),
            ["find résumé⚙"]
        );

        assert!(send(&mut field, &mut tree, &mut clipboard, paste()).is_empty());
        send(
            &mut field,
            &mut tree,
            &mut clipboard,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        );
        dispatch(
            &mut field,
            &mut tree,
            &renderer,
            layout,
            Action::Focus,
            None,
        );
        clipboard.reply("stale");
        assert!(send(&mut field, &mut tree, &mut clipboard, redraw()).is_empty());
    }

    /// A script pasted, typed over by a screen reader or added to by one is
    /// the same script afterwards. Enter in a field of one line adds nothing.
    #[test]
    fn a_field_that_keeps_lines_takes_a_script_as_it_is() {
        use cosmic::iced::keyboard::{self, Key, key::Named};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let script = "if true; then\r\n\techo hi\u{1b}\r\nfi";
        for (keeps, given) in [
            (true, "if true; then\n\techo hi\nfi"),
            (false, "if true; thenecho hifi"),
        ] {
            let make = || {
                let field = TextInput::new("Command", "").on_input(|value| value);
                if keeps { field.keeps_lines() } else { field }
            };
            for action in [Action::SetValue, Action::ReplaceSelectedText] {
                let mut field = make();
                let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
                let node = field.layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, FIELD),
                );
                let data = Some(ActionData::Value(script.into()));
                let layout = Layout::new(&node);
                let sent = dispatch(&mut field, &mut tree, &renderer, layout, action, data);
                assert_eq!(sent, [given]);
            }

            let mut field = make();
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            let node = field.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, FIELD),
            );
            let layout = Layout::new(&node);
            dispatch(
                &mut field,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None,
            );
            let press = |key: Key, code, modifiers, text: Option<&str>| {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    modified_key: key.clone(),
                    key,
                    physical_key: keyboard::key::Physical::Code(code),
                    location: keyboard::Location::Standard,
                    modifiers,
                    text: text.map(Into::into),
                    repeat: false,
                })
            };
            let mut clipboard = DeferredClipboard::default();
            let enter = press(
                Key::Named(Named::Enter),
                keyboard::key::Code::Enter,
                keyboard::Modifiers::empty(),
                Some("\r"),
            );
            assert!(point(&mut field, &mut tree, &mut clipboard, 1.0, enter).is_empty());
            let paste = press(
                Key::Character("v".into()),
                keyboard::key::Code::KeyV,
                keyboard::Modifiers::COMMAND,
                None,
            );
            assert!(point(&mut field, &mut tree, &mut clipboard, 1.0, paste).is_empty());
            clipboard.reply(script);
            let sent = point(&mut field, &mut tree, &mut clipboard, 1.0, redraw());
            assert_eq!(sent, [given]);

            // One line copied whole is still one line.
            let mut field = make();
            tree.diff(&mut field as &mut dyn Widget<String, Theme, Renderer>);
            let paste = press(
                Key::Character("v".into()),
                keyboard::key::Code::KeyV,
                keyboard::Modifiers::COMMAND,
                None,
            );
            assert!(point(&mut field, &mut tree, &mut clipboard, 1.0, paste).is_empty());
            clipboard.reply("cat inbox\r\n");
            let sent = point(&mut field, &mut tree, &mut clipboard, 1.0, redraw());
            assert_eq!(sent, ["cat inbox"]);
        }
    }

    /// Only the first of several lines shows. What is typed after a paste goes in
    /// at the end of the last, so the caret isn't at the start of the field.
    #[test]
    fn the_caret_is_past_the_first_line_when_it_is_on_a_later_one() {
        use cosmic::iced::core::InputMethod;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let caret = |value: &'static str| {
            let mut field = TextInput::new("Command", value)
                .on_input(|value| value)
                .keeps_lines();
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            tree.diff(&mut field as &mut dyn Widget<String, Theme, Renderer>);
            let limits = layout::Limits::new(Size::ZERO, FIELD);
            let node = field.layout(&mut tree, &renderer, &limits);
            let layout = Layout::new(&node);
            dispatch(
                &mut field,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None,
            );
            tree.children[0]
                .state
                .downcast_mut::<widget::text_input::State>()
                .move_cursor_to_end();
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            field.update(
                &mut tree,
                &redraw(),
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &layout.bounds(),
            );
            let InputMethod::Enabled { cursor, .. } = shell.input_method() else {
                panic!("the field has the keyboard");
            };
            cursor.x
        };
        assert!(caret("set -eu") > caret(""));
        for later in ["set -eu\ncat inbox", "set -eu\r\ncat inbox"] {
            assert_eq!(caret(later), caret("set -eu"));
        }
    }

    /// Typing at the end of the line that shows stays on that line, though a
    /// line break follows it.
    #[test]
    fn typing_before_a_line_break_stays_there() {
        let mut value = "cd x\n".to_owned();
        let mut tree = typed_tree(&value);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for (typed, wanted) in [("", "cd x\n"), ("y", "cd xy\n"), ("z", "cd xyz\n")] {
            let mut field = TextInput::new("Name", value.clone())
                .on_input(|value| value)
                .keeps_lines();
            tree.diff(&mut field as &mut dyn Widget<String, Theme, Renderer>);
            if typed.is_empty() {
                let limits = layout::Limits::new(Size::ZERO, FIELD);
                let node = field.layout(&mut tree, &renderer, &limits);
                let layout = Layout::new(&node);
                let focus = Action::Focus;
                dispatch(&mut field, &mut tree, &renderer, layout, focus, None);
                tree.children[0]
                    .state
                    .downcast_mut::<widget::text_input::State>()
                    .move_cursor_to("cd x".len());
                continue;
            }
            let press = type_event(typed);
            let sent = point(&mut field, &mut tree, &mut clipboard::Null, 1.0, press);
            assert_eq!(sent, [wanted]);
            value = wanted.to_owned();
        }
    }

    fn type_event(text: &str) -> Event {
        use cosmic::iced::keyboard::{self, Key};

        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(text.into()),
            modified_key: Key::Character(text.into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyY),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(text.into()),
            repeat: false,
        })
    }

    /// The desktop's primary selection, answered at once.
    struct PrimarySelection(String);

    impl Clipboard for PrimarySelection {
        fn read_text(&self, kind: clipboard::Kind, reply: PasteReply) {
            assert_eq!(kind, clipboard::Kind::Primary);
            reply(Some(self.0.clone()));
        }

        fn write(&mut self, kind: clipboard::Kind, contents: String) {
            assert_eq!(kind, clipboard::Kind::Primary);
            self.0 = contents;
        }
    }

    const FIELD: Size = Size::new(400.0, 60.0);

    /// What `field` answers to `event`, with the pointer at `x`.
    fn point<Message: Clone + 'static>(
        field: &mut dyn Widget<Message, Theme, Renderer>,
        tree: &mut Tree,
        clipboard: &mut dyn Clipboard,
        x: f32,
        event: Event,
    ) -> Vec<Message> {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let node = field.layout(tree, &renderer, &layout::Limits::new(Size::ZERO, FIELD));
        let layout = Layout::new(&node);
        let position = cosmic::iced::Point::new(x, node.bounds().height / 2.0);
        let mut messages = Vec::new();
        field.update(
            tree,
            &event,
            layout,
            mouse::Cursor::Available(position),
            &renderer,
            clipboard,
            &mut Shell::new(&mut messages),
            &layout.bounds(),
        );
        messages
    }

    fn pressed(button: mouse::Button) -> Event {
        Event::Mouse(mouse::Event::ButtonPressed(button))
    }

    fn moved(x: f32) -> Event {
        Event::Mouse(mouse::Event::CursorMoved {
            position: cosmic::iced::Point::new(x, 10.0),
        })
    }

    fn redraw() -> Event {
        Event::Window(cosmic::iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        ))
    }

    #[test]
    fn a_middle_click_pastes_the_primary_selection_into_a_field() {
        let mut field = TextInput::new("Search settings", "find").on_input(|value| value);
        let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
        let mut primary = PrimarySelection("res\nult ".into());
        let middle = pressed(mouse::Button::Middle);
        assert!(point(&mut field, &mut tree, &mut primary, 1.0, middle).is_empty());
        assert_eq!(
            point(&mut field, &mut tree, &mut primary, 1.0, redraw()),
            ["result find"],
            "it lands where the click was"
        );
    }

    #[test]
    fn selecting_in_a_field_sets_the_primary_selection_unless_it_is_secret() {
        for (secret, held) in [(false, "find"), (true, "before")] {
            let mut field = TextInput::new("Token", "find")
                .secure(secret)
                .on_input(|value| value);
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            let mut primary = PrimarySelection("before".into());
            let released = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
            for (x, event) in [
                (1.0, pressed(mouse::Button::Left)),
                (390.0, moved(390.0)),
                (390.0, released),
            ] {
                point(&mut field, &mut tree, &mut primary, x, event);
            }
            assert_eq!(primary.0, held);
        }
    }

    /// What a field answers to `event` with the pointer at `x`, in an
    /// application that shows the field again with the `value` it was sent.
    fn typed(
        value: &mut String,
        secret: bool,
        tree: &mut Tree,
        clipboard: &mut dyn Clipboard,
        x: f32,
        event: Event,
    ) -> Vec<String> {
        let mut field = TextInput::new("Name", value.clone())
            .secure(secret)
            .on_input(|value| value);
        tree.diff(&mut field as &mut dyn Widget<String, Theme, Renderer>);
        let messages = point(&mut field, tree, clipboard, x, event);
        if let Some(last) = messages.last() {
            value.clone_from(last);
        }
        messages
    }

    fn typed_tree(value: &str) -> Tree {
        let field = TextInput::new("Name", value.to_owned()).on_input(|value: String| value);
        Tree::new(&field as &dyn Widget<String, Theme, Renderer>)
    }

    fn released() -> Event {
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
    }

    /// A long first word, so that `WORD_X` lies well inside it.
    const NAME: &str = "international shipping";
    const WORD_X: f32 = 40.0;

    #[test]
    fn a_drag_inside_selected_text_selects_part_of_it_and_removes_nothing() {
        let mut value = NAME.to_owned();
        let mut tree = typed_tree(&value);
        let mut primary = PrimarySelection(String::new());
        // Past the end, off the field's start, and back where it began.
        let selected = [390.0, -50.0, WORD_X].map(|end| {
            for (x, event) in [
                (1.0, pressed(mouse::Button::Left)),
                (390.0, moved(390.0)),
                (390.0, released()),
            ] {
                typed(&mut value, false, &mut tree, &mut primary, x, event);
            }
            assert_eq!(primary.0, NAME, "all of it is selected");
            primary.0.clear();
            for (x, event) in [
                (WORD_X, pressed(mouse::Button::Left)),
                (WORD_X + 60.0, moved(WORD_X + 60.0)),
                (end, moved(end)),
                (end, released()),
            ] {
                let sent = typed(&mut value, false, &mut tree, &mut primary, x, event);
                assert!(sent.is_empty(), "dragging to {end} sent {sent:?}");
            }
            std::mem::take(&mut primary.0)
        });
        let [after, before, none] = selected;
        assert!(
            !after.is_empty() && !before.is_empty(),
            "{before:?} {after:?}"
        );
        assert_eq!(before + &after, NAME, "each from the press to the end");
        assert_eq!(none, "");
    }

    #[test]
    fn a_double_click_in_selected_text_takes_the_word_under_it() {
        let mut value = NAME.to_owned();
        let mut tree = typed_tree(&value);
        let mut primary = PrimarySelection(String::new());
        // A press too late to be the second of a double click is a first, so
        // each try starts again from everything selected.
        let doubled = (0..20).any(|_| {
            for (x, event) in [
                (1.0, pressed(mouse::Button::Left)),
                (390.0, moved(390.0)),
                (390.0, released()),
                (WORD_X, pressed(mouse::Button::Left)),
                (WORD_X, released()),
                (WORD_X, pressed(mouse::Button::Left)),
                (WORD_X, released()),
            ] {
                typed(&mut value, false, &mut tree, &mut primary, x, event);
            }
            primary.0 == "international"
        });
        assert!(doubled, "{:?} is selected", primary.0);
        assert_eq!(value, NAME);
    }

    /// As in the text editor: every point of a word selects it alone, its
    /// outer letters' outer halves too.
    #[test]
    fn a_double_click_in_a_field_takes_only_the_word_under_it() {
        let mut words = Vec::new();
        for x in (1..90).step_by(2).map(|x| x as f32) {
            let mut value = "foo bar".to_owned();
            let mut tree = typed_tree(&value);
            let mut primary = PrimarySelection(String::new());
            // A press too late to be the second of a double click is a first.
            let doubled = (0..20).any(|_| {
                for event in [pressed(mouse::Button::Left), released()] {
                    typed(&mut value, false, &mut tree, &mut primary, x, event);
                }
                !primary.0.is_empty()
            });
            assert!(doubled, "at {x}");
            if words.last() != Some(&primary.0) {
                words.push(primary.0);
            }
        }
        assert_eq!(words, ["foo", "bar"]);
    }

    #[test]
    fn a_press_on_a_divider_leaves_a_field_its_keyboard_caret_and_selection() {
        use crate::input_trace::{mark_on_resize_handle, unmark_on_resize_handle};

        let blurred = "blurred";
        let mut field = TextInput::new("Find", "find")
            .on_input(|value| value)
            .on_unfocus(blurred.to_owned());
        let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
        let mut primary = PrimarySelection(String::new());
        for (x, event) in [
            (1.0, pressed(mouse::Button::Left)),
            (390.0, moved(390.0)),
            (390.0, released()),
        ] {
            point(&mut field, &mut tree, &mut primary, x, event);
        }
        let selection = |tree: &Tree| {
            let state = tree.children[0]
                .state
                .downcast_ref::<widget::text_input::State>();
            (state.is_focused(), format!("{:?}", state.cursor()))
        };
        let before = selection(&tree);
        assert!(before.0);
        let press = || pressed(mouse::Button::Left);

        mark_on_resize_handle();
        assert!(point(&mut field, &mut tree, &mut primary, 450.0, press()).is_empty());
        assert_eq!(selection(&tree), before);

        unmark_on_resize_handle();
        assert_eq!(
            point(&mut field, &mut tree, &mut primary, 450.0, press()),
            [blurred]
        );
        assert!(!selection(&tree).0);
    }

    /// The desktop's clipboard, holding what was copied to it.
    #[derive(Default)]
    struct Copied(Vec<String>);

    impl Clipboard for Copied {
        fn read_text(&self, _kind: clipboard::Kind, reply: PasteReply) {
            reply(None);
        }

        fn write(&mut self, kind: clipboard::Kind, contents: String) {
            if kind == clipboard::Kind::Standard {
                self.0.push(contents);
            }
        }
    }

    #[test]
    fn shift_delete_and_ctrl_x_cut_the_selection_once_and_nothing_without_one() {
        use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};

        let press = |key: Key, modifiers| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        };
        let shift_delete = || press(Key::Named(Named::Delete), Modifiers::SHIFT);
        let ctrl_x = || press(Key::Character("x".into()), Modifiers::COMMAND);
        // `selected` characters from the start, then `cut`: what the field
        // sends and what the clipboard gets.
        let answer = |secret, selected, cut| {
            let mut value = "hello world".to_owned();
            let mut tree = typed_tree(&value);
            let mut copied = Copied::default();
            let select = press(Key::Named(Named::ArrowRight), Modifiers::SHIFT);
            let events = [pressed(mouse::Button::Left), released()]
                .into_iter()
                .chain(std::iter::repeat_n(select, selected));
            for event in events {
                let sent = typed(&mut value, secret, &mut tree, &mut copied, 1.0, event);
                assert!(sent.is_empty(), "{sent:?}");
            }
            let sent = typed(&mut value, secret, &mut tree, &mut copied, 1.0, cut);
            (sent, copied.0)
        };
        let nothing = || (Vec::<String>::new(), Vec::<String>::new());

        for cut in [shift_delete(), ctrl_x()] {
            let (sent, copied) = answer(false, 5, cut.clone());
            assert_eq!(sent, [" world"], "{cut:?}");
            assert_eq!(copied, ["hello"], "{cut:?}");
            assert_eq!(answer(false, 0, cut.clone()), nothing(), "{cut:?}");
        }
        // A hidden value is neither copied nor cut; Shift+Delete deletes.
        assert_eq!(answer(true, 5, ctrl_x()), nothing());
        let (sent, copied) = answer(true, 5, shift_delete());
        assert_eq!(sent, [" world"]);
        assert!(copied.is_empty(), "{copied:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn text_dropped_on_a_field_reaches_the_application_as_a_copy() {
        use cosmic::iced::advanced::clipboard::DndDestinationRectangles;
        use cosmic::iced::clipboard::dnd::{DndAction, DndEvent, DndSurface, OfferEvent};
        use cosmic::iced::runtime::window::raw_window_handle::{
            HandleError, HasWindowHandle, WindowHandle,
        };

        struct NoWindow;
        impl HasWindowHandle for NoWindow {
            fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
                Err(HandleError::Unavailable)
            }
        }
        let destinations = |field: &mut TextInput<'_, String>, tree: &mut Tree| {
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let node = field.layout(tree, &renderer, &layout::Limits::new(Size::ZERO, FIELD));
            let mut rectangles = DndDestinationRectangles::new();
            field.drag_destinations(tree, Layout::new(&node), &renderer, &mut rectangles);
            rectangles.into_rectangles()
        };

        for (keeps, dropped) in [(false, "result find"), (true, "re\nsult find")] {
            let mut field = TextInput::new("Name", "find").on_input(|value| value);
            if keeps {
                field = field.keeps_lines();
            }
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            let rectangles = destinations(&mut field, &mut tree);
            let [destination] = &rectangles[..] else {
                panic!("one field is one destination");
            };
            // The other application deletes what it drags once it is moved.
            assert_eq!(destination.actions, DndAction::Copy);
            assert_eq!(destination.preferred, DndAction::Copy);
            let mime_type = "text/plain;charset=utf-8".to_owned();
            let sent: Vec<_> = [
                OfferEvent::Enter {
                    x: destination.rectangle.x + 1.0,
                    y: destination.rectangle.y + 1.0,
                    mime_types: vec![mime_type.clone()],
                    surface: DndSurface(std::sync::Arc::new(NoWindow)),
                },
                OfferEvent::Drop,
                OfferEvent::Data {
                    data: b"re\nsult ".to_vec(),
                    mime_type,
                },
            ]
            .into_iter()
            .flat_map(|event| {
                let event = Event::Dnd(DndEvent::Offer(Some(destination.id), event));
                point(&mut field, &mut tree, &mut clipboard::Null, 1.0, event)
            })
            .collect();
            assert_eq!(sent, [dropped]);
        }

        let mut disabled: TextInput<'_, String> = TextInput::new("Name", "find");
        let mut tree = Tree::new(&disabled as &dyn Widget<String, Theme, Renderer>);
        assert!(destinations(&mut disabled, &mut tree).is_empty());
    }

    /// The menu copies and cuts what this answers, so a hidden value would
    /// reach the clipboard as it is.
    #[test]
    fn a_hidden_fields_menu_has_nothing_to_copy() {
        use cosmic::widget::HasSelectableText;

        for (secret, offered) in [(false, Some("find")), (true, None)] {
            let field = TextInput::new("Token", "find")
                .secure(secret)
                .on_input(|value| value);
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            field.inner.select_all(&mut tree.children[0]);
            assert_eq!(
                field.inner.selected_text(&tree.children[0]).as_deref(),
                offered
            );
        }
    }

    /// The field's menu is drawn over the window, where a screen reader
    /// doesn't look, so the field says what is in it, which item the keys are
    /// on, and does what is chosen there.
    #[test]
    fn a_reader_reads_a_fields_open_menu_and_chooses_from_it() {
        use cosmic::iced::keyboard::{self, Key, key::Named};
        use cosmic::widget::HasSelectableText;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let down = Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::ArrowDown),
            modified_key: Key::Named(Named::ArrowDown),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowDown),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let sent_and_copied = [("Cut", 1, 1), ("Copy", 0, 1), ("Select All", 0, 0)];
        for (chosen, sent, copied) in sent_and_copied {
            let mut field = TextInput::new("Search settings", "find").on_input(|value| value);
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            let mut clipboard = Copied::default();
            let node = field.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, FIELD),
            );
            let layout = Layout::new(&node);
            dispatch(
                &mut field,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None,
            );
            field.inner.select_all(&mut tree.children[0]);
            let read = |field: &TextInput<'_, String>, tree: &Tree| -> Vec<(NodeId, Node)> {
                field
                    .a11y_nodes(layout, tree, mouse::Cursor::Unavailable)
                    .into()
            };
            let menu = |nodes: &[(NodeId, Node)]| {
                nodes
                    .iter()
                    .find(|(_, node)| node.role() == Role::Menu)
                    .map(|(_, node)| node.clone())
            };
            assert!(menu(&read(&field, &tree)).is_none());

            let right = pressed(mouse::Button::Right);
            point(&mut field, &mut tree, &mut clipboard, 10.0, right);
            let mut over = |field: &mut TextInput<'_, String>, tree: &mut Tree, event: &Event| {
                let mut messages = Vec::new();
                let viewport = Rectangle::with_size(window);
                let mut menu = field
                    .overlay(tree, layout, &renderer, &viewport, Vector::ZERO)
                    .expect("the menu is open");
                let measured = menu.as_overlay_mut().layout(&renderer, window);
                menu.as_overlay_mut().update(
                    event,
                    Layout::new(&measured),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard,
                    &mut Shell::new(&mut messages),
                );
                messages
            };
            assert!(over(&mut field, &mut tree, &down).is_empty());

            let nodes = read(&field, &tree);
            let shown = menu(&nodes).expect("the open menu is in the tree");
            assert!(shown.is_modal(), "it holds the reader's focus");
            let items: Vec<_> = nodes
                .iter()
                .filter(|(_, node)| node.role() == Role::MenuItem)
                .collect();
            assert_eq!(
                items
                    .iter()
                    .map(|(_, node)| node.label().unwrap())
                    .collect::<Vec<_>>(),
                ["Cut", "Copy", "Paste", "Select All"]
            );
            assert!(items.iter().all(|(id, node)| {
                shown.children().contains(id) && node.supports_action(Action::Click)
            }));
            assert_eq!(shown.active_descendant(), Some(items[0].0));

            let target = items
                .iter()
                .find(|(_, node)| node.label() == Some(chosen))
                .unwrap()
                .0;
            let click = Event::A11y(
                Id::from(target.0),
                ActionRequest {
                    action: Action::Click,
                    target_tree: TreeId::ROOT,
                    target_node: target,
                    data: None,
                },
            );
            let messages = over(&mut field, &mut tree, &click);
            assert_eq!(messages, vec![String::new(); sent], "{chosen}");
            assert_eq!(clipboard.0, vec!["find".to_owned(); copied], "{chosen}");
            assert!(menu(&read(&field, &tree)).is_none(), "{chosen} closes it");
        }
    }

    /// Text that can be selected opens the same menu, and has to say so itself.
    #[test]
    fn a_reader_reads_the_open_menu_of_selectable_text_and_copies_from_it() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        // Text can only be selected once it is an element.
        let mut text: Element<'_, String> = widget::selectable_text("cargo test").into();
        let mut tree = Tree::new(text.as_widget());
        let mut clipboard = Copied::default();
        let opened = [
            (vec!["Select All"], "Select All"),
            (vec!["Copy", "Select All"], "Copy"),
        ];
        for (offered, chosen) in opened {
            let right = pressed(mouse::Button::Right);
            point(text.as_widget_mut(), &mut tree, &mut clipboard, 2.0, right);

            let text = text.as_widget_mut();
            let node = text.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, FIELD),
            );
            let layout = Layout::new(&node);
            let viewport = Rectangle::with_size(window);
            let measured = text
                .overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO)
                .expect("the menu is open")
                .as_overlay_mut()
                .layout(&renderer, window);
            let read = |text: &dyn Widget<String, Theme, Renderer>, tree: &Tree| {
                let nodes: Vec<(NodeId, Node)> = text
                    .a11y_nodes(layout, tree, mouse::Cursor::Unavailable)
                    .into();
                nodes
                    .into_iter()
                    .filter(|(_, node)| node.role() == Role::MenuItem)
                    .collect::<Vec<_>>()
            };
            let items = read(&*text, &tree);
            assert_eq!(
                items
                    .iter()
                    .map(|(_, node)| node.label().unwrap())
                    .collect::<Vec<_>>(),
                offered
            );

            let target = items
                .iter()
                .find(|(_, node)| node.label() == Some(chosen))
                .unwrap()
                .0;
            let click = Event::A11y(
                Id::from(target.0),
                ActionRequest {
                    action: Action::Click,
                    target_tree: TreeId::ROOT,
                    target_node: target,
                    data: None,
                },
            );
            let mut messages = Vec::new();
            text.overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO)
                .expect("the menu is open")
                .as_overlay_mut()
                .update(
                    &click,
                    Layout::new(&measured),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard,
                    &mut Shell::new(&mut messages),
                );
            assert!(messages.is_empty());
            assert!(read(&*text, &tree).is_empty(), "{chosen} closes it");
        }
        assert_eq!(clipboard.0, ["cargo test"]);
    }

    #[test]
    fn a_text_editor_shares_its_selection_and_pastes_on_a_middle_click() {
        use cosmic::iced::widget::text_editor::{self, Action, Edit};

        let mut content = text_editor::Content::with_text("one line");
        let mut primary = PrimarySelection("before".into());
        let mut tree = Tree::new(
            &cosmic::iced::widget::text_editor(&content).on_action(|action| action)
                as &dyn Widget<Action, Theme, Renderer>,
        );
        let mut send = |content: &mut text_editor::Content<Renderer>, x, event| {
            let actions = {
                let mut editor =
                    cosmic::iced::widget::text_editor(&*content).on_action(|action| action);
                point(&mut editor, &mut tree, &mut primary, x, event)
            };
            for action in &actions {
                content.perform(action.clone());
            }
            (actions, primary.0.clone())
        };
        let released = || Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));

        // A release that ends no press here publishes nothing.
        content.perform(Action::SelectAll);
        assert_eq!(send(&mut content, 1.0, released()).1, "before");

        send(&mut content, 1.0, pressed(mouse::Button::Left));
        send(&mut content, 390.0, moved(390.0));
        assert_eq!(send(&mut content, 390.0, released()).1, "one line");

        let (actions, _) = send(&mut content, 390.0, pressed(mouse::Button::Middle));
        assert!(matches!(actions[..], [Action::Click(_)]), "{actions:?}");
        let (actions, _) = send(&mut content, 390.0, redraw());
        assert!(
            matches!(actions[..], [Action::Edit(Edit::Paste(_))]),
            "{actions:?}"
        );
        assert_eq!(content.text().trim_end(), "one lineone line");

        // A double click where there is no text to select publishes nothing.
        let mut empty = text_editor::Content::with_text("");
        for _ in 0..2 {
            send(&mut empty, 1.0, pressed(mouse::Button::Left));
            assert_eq!(send(&mut empty, 1.0, released()).1, "one line");
        }
    }

    /// What the form editor of `content` answers to `event` with the pointer
    /// at `x`, once `content` has done it.
    fn point_in_editor(
        content: &mut widget::text_editor::Content<Renderer>,
        tree: &mut Tree,
        x: f32,
        event: Event,
    ) -> Vec<widget::text_editor::Action> {
        let mut primary = PrimarySelection(String::new());
        let actions = {
            let mut editor = TextEditor::new("Message", &*content).on_action(|action| action);
            point(&mut editor, tree, &mut primary, x, event)
        };
        for action in &actions {
            content.perform(action.clone());
        }
        actions
    }

    fn editor_tree(content: &widget::text_editor::Content<Renderer>) -> Tree {
        let editor = TextEditor::new("Message", content).on_action(|action| action);
        Tree::new(&editor as &dyn Widget<widget::text_editor::Action, Theme, Renderer>)
    }

    #[test]
    fn the_first_click_after_a_right_click_places_the_caret() {
        use widget::text_editor::{Action, Content};

        let mut content = Content::with_text("one line");
        let mut tree = editor_tree(&content);
        let right = pressed(mouse::Button::Right);
        assert!(point_in_editor(&mut content, &mut tree, 1.0, right).is_empty());
        let left = pressed(mouse::Button::Left);
        let actions = point_in_editor(&mut content, &mut tree, 390.0, left);
        assert!(matches!(actions[..], [Action::Click(_)]), "{actions:?}");
        assert_eq!(content.cursor().position.column, "one line".len());
    }

    #[test]
    fn shift_and_a_click_extend_the_selection_in_a_text_editor() {
        use cosmic::iced::keyboard::{self, Modifiers};
        use widget::text_editor::{Action, Content};

        let (start, end) = (1.0, 390.0);
        let modified = |held| Event::Keyboard(keyboard::Event::ModifiersChanged(held));
        let released = || Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let mut content = Content::with_text("one line");
        let mut tree = editor_tree(&content);
        let mut send = |x, event| {
            let actions = point_in_editor(&mut content, &mut tree, x, event);
            (actions, content.selection())
        };

        send(start, pressed(mouse::Button::Left));
        send(start, released());
        send(start, modified(Modifiers::SHIFT));
        // The second press soon after the first is no double click.
        for _ in 0..2 {
            let (actions, selected) = send(end, pressed(mouse::Button::Left));
            assert!(matches!(actions[..], [Action::Drag(_)]), "{actions:?}");
            assert_eq!(selected.as_deref(), Some("one line"));
            send(end, released());
        }

        // Held, it goes on as a drag.
        send(end, pressed(mouse::Button::Left));
        assert_eq!(send(start, moved(start)).1, None);
        assert_eq!(send(end, moved(end)).1.as_deref(), Some("one line"));
        send(end, released());

        send(end, modified(Modifiers::empty()));
        let (actions, selected) = send(end, pressed(mouse::Button::Left));
        assert!(matches!(actions[..], [Action::Click(_)]), "{actions:?}");
        assert_eq!(selected, None);
    }

    /// Every point of a word selects it, its outer letters' outer halves too,
    /// where the caret lands on the word's edge.
    #[test]
    fn a_double_click_takes_only_the_word_under_it() {
        use widget::text_editor::{Action, Content};

        let mut carets = std::collections::BTreeSet::new();
        for x in (1..90).step_by(2).map(|x| x as f32) {
            let mut content = Content::with_text("foo bar");
            let mut tree = editor_tree(&content);
            // A press too late to be the second of a double click is a first.
            let doubled = (0..20).any(|_| {
                let press = pressed(mouse::Button::Left);
                let actions = point_in_editor(&mut content, &mut tree, x, press);
                matches!(actions[..], [Action::SelectWord])
            });
            assert!(doubled, "at {x}");
            let caret = content.cursor().position.column;
            let word = if caret <= 3 { "foo" } else { "bar" };
            assert_eq!(content.selection().as_deref(), Some(word), "at {caret}");
            carets.insert(caret);
        }
        assert!(carets.contains(&3) && carets.contains(&4), "{carets:?}");
    }

    #[test]
    fn text_editor_drops_a_pending_paste_when_content_is_replaced() {
        use cosmic::iced::{
            advanced::{text::highlighter::PlainText, widget::operation::Focusable},
            widget::text_editor,
            window,
        };
        use cosmic::widget::HasSelectableText;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut clipboard = DeferredClipboard::default();
        let mut content = text_editor::Content::with_text("old file");
        let mut tree = {
            let editor = cosmic::iced::widget::text_editor(&content).on_action(|action| action);
            let mut tree = Tree::new(&editor as &dyn Widget<text_editor::Action, Theme, Renderer>);
            tree.state
                .downcast_mut::<text_editor::State<PlainText>>()
                .focus();
            editor.request_paste(&mut tree, &clipboard);
            tree
        };

        content = text_editor::Content::with_text("new file");
        let mut editor = cosmic::iced::widget::text_editor(&content).on_action(|action| action);
        tree.diff(&mut editor as &mut dyn Widget<text_editor::Action, Theme, Renderer>);
        clipboard.reply("old clipboard contents");
        let node = editor.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 180.0)),
        );
        let layout = Layout::new(&node);
        let mut messages = Vec::new();
        editor.update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
            layout,
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &layout.bounds(),
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn mounted_field_exposes_unicode_value_and_routes_selection_and_edit_to_callback() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let id = Id::new("test.editable.search");
        let mut input = TextInput::new("Search settings", "aé👩‍💻z")
            .id(id.clone())
            .on_input(|value| value);
        let mut tree = Tree::new(&input as &dyn Widget<String, Theme, Renderer>);
        assert!(
            tree.id.is_none(),
            "decorator must not duplicate native state ownership"
        );
        assert!(IdEq::eq(tree.children[0].id.as_ref().unwrap(), &id));
        let node = input.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 60.0)),
        );
        let layout = Layout::new(&node);
        let accessible = input.a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
        let shifted = input.a11y_nodes(
            layout.with_virtual_offset(cosmic::iced::Vector::new(11.0, 37.0)),
            &tree,
            mouse::Cursor::Unavailable,
        );
        for (normal, shifted) in accessible
            .root()
            .iter()
            .chain(accessible.children())
            .zip(shifted.root().iter().chain(shifted.children()))
        {
            assert_eq!(normal.id(), shifted.id());
            if let Some(bounds) = normal.node().bounds() {
                let moved = shifted.node().bounds().unwrap();
                assert_eq!(moved.x0, bounds.x0 - 11.0);
                assert_eq!(moved.x1, bounds.x1 - 11.0);
                assert_eq!(moved.y0, bounds.y0 - 37.0);
                assert_eq!(moved.y1, bounds.y1 - 37.0);
            }
        }

        assert!(IdEq::eq(accessible.root()[0].id(), &A11yId::from(id)));
        assert_eq!(accessible.root()[0].node().role(), Role::TextInput);
        assert_eq!(accessible.root()[0].node().label(), Some("Search settings"));
        assert_eq!(accessible.root()[0].node().value(), Some("aé👩‍💻z"));
        assert_eq!(
            accessible.children()[0].node().character_lengths(),
            &[1, 2, 11, 1]
        );
        assert!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None
            )
            .is_empty()
        );
        assert!(
            tree.children[0]
                .state
                .downcast_ref::<widget::text_input::State>()
                .is_focused()
        );
        let run = tree.state.downcast_ref::<State>().run_node_id();
        let selection = TextSelection {
            anchor: TextPosition {
                node: run,
                character_index: 1,
            },
            focus: TextPosition {
                node: run,
                character_index: 3,
            },
        };
        dispatch(
            &mut input,
            &mut tree,
            &renderer,
            layout,
            Action::SetTextSelection,
            Some(ActionData::SetTextSelection(selection)),
        );
        assert_eq!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::ReplaceSelectedText,
                Some(ActionData::Value("X".into()))
            ),
            vec!["aXz"]
        );
        assert_eq!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::SetValue,
                Some(ActionData::Value("new\nvalue".into()))
            ),
            vec!["newvalue"]
        );
        // An action from a stale/foreign run must not alter this field.
        dispatch(
            &mut input,
            &mut tree,
            &renderer,
            layout,
            Action::SetTextSelection,
            Some(ActionData::SetTextSelection(TextSelection {
                anchor: TextPosition {
                    node: NodeId(0),
                    character_index: 0,
                },
                focus: TextPosition {
                    node: NodeId(0),
                    character_index: 3,
                },
            })),
        );
        assert_eq!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::ReplaceSelectedText,
                Some(ActionData::Value("!".into()))
            ),
            vec!["newvalue!"]
        );
    }
    #[test]
    fn secret_and_private_fields_never_publish_their_actual_value() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let secret = "évery-secret-value";
        for private in [false, true] {
            let mut input = TextInput::new("Credential", secret).on_input(|value| value);
            input = if private {
                input.private()
            } else {
                input.secure(true)
            };
            let mut tree = Tree::new(&input as &dyn Widget<String, Theme, Renderer>);
            let node = input.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 60.0)),
            );
            let accessible =
                input.a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            for node in accessible.root().iter().chain(accessible.children()) {
                assert!(
                    !node
                        .node()
                        .value()
                        .is_some_and(|value| value.contains(secret))
                );
                assert!(
                    !node
                        .node()
                        .description()
                        .is_some_and(|value| value.contains(secret))
                );
            }
            if private {
                assert_eq!(accessible.root()[0].node().value(), None);
                assert_eq!(accessible.root()[0].node().text_selection(), None);
                assert!(accessible.children().is_empty());
            } else {
                assert_eq!(accessible.root()[0].node().role(), Role::PasswordInput);
                assert_eq!(
                    accessible.root()[0].node().value(),
                    Some("••••••••••••••••••")
                );
            }
        }
    }
    #[test]
    fn assistive_focus_notifies_once_after_runtime_focus_operation_and_again_after_blur() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut input = TextInput::new("URL", "https://example.com")
            .private()
            .on_input(|value| value)
            .on_focus("focused".to_owned());
        let mut tree = Tree::new(&input as &dyn Widget<String, Theme, Renderer>);
        let node = input.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 60.0)),
        );
        let layout = Layout::new(&node);
        let id = tree.state.downcast_ref::<State>().id.clone();
        // This is the production Winit order: operate focus, then A11y event.
        input.operate(
            &mut tree,
            layout,
            &renderer,
            &mut cosmic::iced::advanced::widget::operation::focusable::focus::<()>(id),
        );
        assert_eq!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None
            ),
            vec!["focused"]
        );
        assert!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None
            )
            .is_empty()
        );
        input.operate(
            &mut tree,
            layout,
            &renderer,
            &mut cosmic::iced::advanced::widget::operation::focusable::focus::<()>(Id::unique()),
        );
        assert_eq!(
            dispatch(
                &mut input,
                &mut tree,
                &renderer,
                layout,
                Action::Focus,
                None
            ),
            vec!["focused"]
        );
    }
    #[test]
    fn unicode_cursor_roundtrips_only_grapheme_boundaries() {
        let text = "é e\u{301} 👩‍💻";
        for index in 0..=text.graphemes(true).count() {
            assert_eq!(
                character_to_grapheme(text, grapheme_to_character(text, index)),
                Some(index)
            );
        }
        assert_eq!(character_to_grapheme(text, 999), None);
    }
    #[test]
    fn retained_identity_rebinds_for_a_different_field() {
        let mut state = State::new(None, "Search settings");
        let old = state.run_id.clone();
        state.bind(None, "Search settings");
        assert_eq!(state.run_id, old);
        state.bind(None, "Device name");
        assert_ne!(state.run_id, old);
    }

    /// Tab and Shift+Tab pass over a disabled text input instead of landing on
    /// it and losing focus on the next diff.
    #[test]
    fn disabled_text_input_is_passed_over_by_tab_traversal() {
        use cosmic::iced::advanced::widget::operation::{self, Outcome, focusable};
        use std::sync::{Arc, Mutex};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 200.0));
        let before = Id::new("test.input.tab.before");
        let field_id = Id::new("test.input.tab.disabled");
        let after = Id::new("test.input.tab.after");
        let build = || -> Element<'static, u8> {
            widget::column::with_children(vec![
                widget::button::custom(widget::text("Before"))
                    .id(before.clone())
                    .on_press(1_u8)
                    .into(),
                TextInput::new("Saved URL", "https://example.test")
                    .id(field_id.clone())
                    .into(),
                widget::button::custom(widget::text("After"))
                    .id(after.clone())
                    .on_press(2_u8)
                    .into(),
            ])
            .into()
        };
        let run = |element: &mut Element<'static, u8>,
                   tree: &mut Tree,
                   mut operation: Box<dyn Operation>| {
            let node = element.as_widget_mut().layout(tree, &renderer, &limits);
            loop {
                element.as_widget_mut().operate(
                    tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        };
        let focused = |element: &mut Element<'static, u8>, tree: &mut Tree| {
            let found: Arc<Mutex<Option<Id>>> = Arc::default();
            let sink = Arc::clone(&found);
            run(
                element,
                tree,
                Box::new(operation::map(focusable::find_focused(), move |id| {
                    *sink.lock().unwrap() = Some(id);
                })),
            );
            found.lock().unwrap().clone()
        };

        let mut view = build();
        let mut tree = Tree::new(&view);
        for expected in [&before, &after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_next()));
            view = build();
            tree.diff(view.as_widget_mut());
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }
        for expected in [&after, &before] {
            run(&mut view, &mut tree, Box::new(focusable::focus_previous()));
            view = build();
            tree.diff(view.as_widget_mut());
            assert_eq!(focused(&mut view, &mut tree), Some(expected.clone()));
        }
    }

    #[test]
    fn held_keys_replay_in_order_into_one_line_text_input() {
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use iced_winit::input_hold::InputHoldQueue;

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Msg {
            Input(String),
            Submit(String),
        }

        let char_press = |ch: &str, code: key::Code| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Character(ch.into()),
                modified_key: Key::Character(ch.into()),
                physical_key: key::Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: Some(ch.into()),
                repeat: false,
            })
        };
        let named_press = |named: key::Named, code: key::Code| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(named),
                modified_key: Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let command_press = |ch: &str, code: key::Code| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Character(ch.into()),
                modified_key: Key::Character(ch.into()),
                physical_key: key::Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::COMMAND,
                text: None,
                repeat: false,
            })
        };

        let replay_into_field =
            |initial: &str, batches: Vec<Vec<Event>>| -> (String, Option<String>) {
                let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
                let win = iced_winit::core::window::Id::unique();
                let field_id = Id::new("held-replay-one-line");
                let bounds = Size::new(400.0, 60.0);
                let mut value = initial.to_owned();
                let mut submitted = None;

                let build = |value: &str,
                             cache: Cache,
                             renderer: &mut Renderer|
                 -> UserInterface<'static, Msg, Theme, Renderer> {
                    UserInterface::build(
                        Element::from(
                            TextInput::new("Field", value.to_owned())
                                .id(field_id.clone())
                                .on_input(Msg::Input)
                                .on_submit(Msg::Submit),
                        ),
                        bounds,
                        cache,
                        renderer,
                    )
                };

                let mut ui = build(&value, Cache::new(), &mut renderer);
                ui.operate(
                    &renderer,
                    &mut operation::focusable::focus::<()>(field_id.clone()),
                );
                ui.operate(
                    &renderer,
                    &mut operation::text_input::move_cursor_to_end::<()>(field_id.clone()),
                );

                // While the window stands still, hold every arriving event batch.
                let mut hold = InputHoldQueue::default();
                let mut observed = 0_usize;
                for batch in batches {
                    let mut raw: Vec<_> = batch.into_iter().map(|ev| (Some(win), ev)).collect();
                    hold.hold_from(&mut raw, |_| mouse::Cursor::Unavailable, |_| observed += 1);
                    assert!(raw.is_empty());
                }
                assert!(observed > 0);
                assert_eq!(value, initial, "model stays frozen while held");

                // Release and replay one event at a time, updating the model and
                // rebuilding the view whenever an event produces messages.
                while let Some(held) = hold.pop_next() {
                    let mut messages = Vec::new();
                    let _ = ui.update(
                        std::slice::from_ref(&held.event),
                        held.cursor,
                        &mut renderer,
                        &mut clipboard::Null,
                        &mut messages,
                    );
                    if !messages.is_empty() {
                        let cache = ui.into_cache();
                        for message in messages {
                            match message {
                                Msg::Input(next) => value = next,
                                Msg::Submit(next) => submitted = Some(next),
                            }
                        }
                        ui = build(&value, cache, &mut renderer);
                    }
                }
                (value, submitted)
            };

        // Typing "a", "b", "c" across separate turns keeps every key in order.
        assert_eq!(
            replay_into_field(
                "old",
                vec![
                    vec![char_press("a", key::Code::KeyA)],
                    vec![char_press("b", key::Code::KeyB)],
                    vec![char_press("c", key::Code::KeyC)],
                ],
            ),
            ("oldabc".to_owned(), None),
        );

        // Editing keys ("a", "b", Backspace, "c") compose in order -> "oldac".
        assert_eq!(
            replay_into_field(
                "old",
                vec![
                    vec![char_press("a", key::Code::KeyA)],
                    vec![char_press("b", key::Code::KeyB)],
                    vec![named_press(key::Named::Backspace, key::Code::Backspace)],
                    vec![char_press("c", key::Code::KeyC)],
                ],
            ),
            ("oldac".to_owned(), None),
        );

        // Typing "a", "b", "c" then pressing Enter submits the full "oldabc".
        assert_eq!(
            replay_into_field(
                "old",
                vec![
                    vec![char_press("a", key::Code::KeyA)],
                    vec![char_press("b", key::Code::KeyB)],
                    vec![char_press("c", key::Code::KeyC)],
                    vec![named_press(key::Named::Enter, key::Code::Enter)],
                ],
            ),
            ("oldabc".to_owned(), Some("oldabc".to_owned())),
        );

        // Select-all then typing replaces the old text cleanly.
        assert_eq!(
            replay_into_field(
                "old",
                vec![
                    vec![
                        Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::COMMAND)),
                        command_press("a", key::Code::KeyA),
                    ],
                    vec![
                        Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::empty())),
                        char_press("x", key::Code::KeyX),
                    ],
                    vec![char_press("y", key::Code::KeyY)],
                ],
            ),
            ("xy".to_owned(), None),
        );
    }

    #[test]
    fn held_keys_replay_in_order_into_iced_text_input() {
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use iced_winit::input_hold::InputHoldQueue;

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Msg {
            Input(String),
            Submit,
        }

        let char_press = |ch: &str, code: key::Code| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Character(ch.into()),
                modified_key: Key::Character(ch.into()),
                physical_key: key::Physical::Code(code),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: Some(ch.into()),
                repeat: false,
            })
        };
        let enter_press = Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(key::Named::Enter),
            modified_key: Key::Named(key::Named::Enter),
            physical_key: key::Physical::Code(key::Code::Enter),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        });

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let win = iced_winit::core::window::Id::unique();
        let field_id = Id::new("held-replay-iced-text-input");
        let bounds = Size::new(400.0, 60.0);
        let mut value = "old".to_owned();
        let mut submitted = None;

        let build = |value: &str,
                     cache: Cache,
                     renderer: &mut Renderer|
         -> UserInterface<'static, Msg, Theme, Renderer> {
            UserInterface::build(
                Element::from(
                    cosmic::iced::widget::text_input::<Msg, Theme, Renderer>("Filter", value)
                        .id(field_id.clone())
                        .on_input(Msg::Input)
                        .on_submit(Msg::Submit),
                ),
                bounds,
                cache,
                renderer,
            )
        };

        let mut ui = build(&value, Cache::new(), &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(field_id.clone()),
        );
        ui.operate(
            &renderer,
            &mut operation::text_input::move_cursor_to_end::<()>(field_id.clone()),
        );

        let mut hold = InputHoldQueue::default();
        for event in [
            char_press("a", key::Code::KeyA),
            char_press("b", key::Code::KeyB),
            char_press("c", key::Code::KeyC),
            enter_press,
        ] {
            let mut raw = vec![(Some(win), event)];
            hold.hold_from(&mut raw, |_| mouse::Cursor::Unavailable, |_| {});
        }

        while let Some(held) = hold.pop_next() {
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&held.event),
                held.cursor,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            if !messages.is_empty() {
                let cache = ui.into_cache();
                for message in messages {
                    match message {
                        Msg::Input(next) => value = next,
                        Msg::Submit => submitted = Some(value.clone()),
                    }
                }
                ui = build(&value, cache, &mut renderer);
            }
        }

        assert_eq!(value, "oldabc");
        assert_eq!(submitted.as_deref(), Some("oldabc"));
    }

    #[test]
    fn combobox_expanded_announces_collapsed_and_expanded_states() {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let list = Id::new("combo.list");
        let active = Id::new("combo.opt");
        let list_node_id: NodeId = A11yId::from(list.clone()).into();
        let active_node_id: NodeId = A11yId::from(active.clone()).into();
        let read_combo = |field: TextInput<'_, String>| {
            let mut field = field;
            let mut tree = Tree::new(&field as &dyn Widget<String, Theme, Renderer>);
            let node = field.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, FIELD),
            );
            let a11y = field.a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            a11y.root()
                .iter()
                .chain(a11y.children())
                .find(|entry| entry.node().role() == Role::EditableComboBox)
                .expect("editable combobox node")
                .node()
                .clone()
        };

        let collapsed = read_combo(
            TextInput::new("Font", "Fira Code")
                .on_input(|v| v)
                .combobox_expanded(list.clone(), Some(active.clone()), false),
        );
        assert_eq!(collapsed.is_expanded(), Some(false));
        assert!(collapsed.controls().is_empty());
        assert_eq!(collapsed.active_descendant(), None);

        let expanded = read_combo(
            TextInput::new("Font", "Fira Code")
                .on_input(|v| v)
                .combobox_expanded(list.clone(), Some(active.clone()), true),
        );
        assert_eq!(expanded.is_expanded(), Some(true));
        assert_eq!(expanded.controls(), [list_node_id].as_slice());
        assert_eq!(expanded.active_descendant(), Some(active_node_id));

        let expanded_none = read_combo(
            TextInput::new("Font", "Fira Code")
                .on_input(|v| v)
                .combobox_expanded(list.clone(), None, true),
        );
        assert_eq!(expanded_none.is_expanded(), Some(true));
        assert_eq!(expanded_none.controls(), [list_node_id].as_slice());
        assert_eq!(expanded_none.active_descendant(), None);

        let default_open = read_combo(
            TextInput::new("Font", "Fira Code")
                .on_input(|v| v)
                .combobox(list, Some(active)),
        );
        assert_eq!(default_open.is_expanded(), Some(true));
        assert_eq!(default_open.controls(), [list_node_id].as_slice());
        assert_eq!(default_open.active_descendant(), Some(active_node_id));
    }

    #[test]
    fn single_line_fields_handle_word_deletion_punctuation_undo_masked_tab_and_keeps_lines() {
        use cosmic::iced::advanced::{clipboard, widget::operation};
        use cosmic::iced::keyboard::{self, Key, Location, Modifiers, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        #[derive(Clone, Debug)]
        enum Msg {
            Input(String),
            Submit(String),
        }

        let word_mod = if cfg!(target_os = "macos") {
            Modifiers::ALT
        } else {
            Modifiers::CTRL
        };
        let cmd_mod = Modifiers::COMMAND;

        let named_key = |named: key::Named, modifiers: Modifiers| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(named),
                modified_key: Key::Named(named),
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        };
        let char_key = |ch: &str, code: key::Code, modifiers: Modifiers, text: Option<&str>| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Character(ch.into()),
                modified_key: Key::Character(ch.into()),
                physical_key: key::Physical::Code(code),
                location: Location::Standard,
                modifiers,
                text: text.map(Into::into),
                repeat: false,
            })
        };

        let run_field = |initial: &str,
                         secure: bool,
                         keeps_lines: bool,
                         events: Vec<Event>|
         -> (String, Vec<String>) {
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let field_id = Id::new("editable-text-field-test");
            let bounds = Size::new(400.0, 60.0);
            let mut value = initial.to_owned();
            let mut submits = Vec::new();
            let build = |value: &str,
                         cache: Cache,
                         renderer: &mut Renderer|
             -> UserInterface<'static, Msg, Theme, Renderer> {
                let mut field = TextInput::new("Field", value.to_owned())
                    .id(field_id.clone())
                    .secure(secure)
                    .on_input(Msg::Input)
                    .on_submit(Msg::Submit);
                if keeps_lines {
                    field = field.keeps_lines();
                }
                UserInterface::build(Element::from(field), bounds, cache, renderer)
            };

            let mut ui = build(&value, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(field_id.clone()),
            );
            for event in events {
                let mut messages = Vec::new();
                let _ = ui.update(
                    std::slice::from_ref(&event),
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                if !messages.is_empty() {
                    let cache = ui.into_cache();
                    for message in messages {
                        match message {
                            Msg::Input(next) => value = next,
                            Msg::Submit(sent) => submits.push(sent),
                        }
                    }
                    ui = build(&value, cache, &mut renderer);
                }
            }
            (value, submits)
        };

        // 1. Ctrl+Backspace after punctuation and several spaces, plus Undo & Redo.
        let (value, _) = run_field(
            "hello,   world!",
            false,
            false,
            vec![
                named_key(key::Named::Backspace, word_mod), // removes "!"
                named_key(key::Named::Backspace, word_mod), // removes "world"
                named_key(key::Named::Backspace, word_mod), // removes ",   "
            ],
        );
        assert_eq!(value, "hello");

        let (value, _) = run_field(
            "foo -> ",
            false,
            false,
            vec![
                named_key(key::Named::Backspace, word_mod), // removes "-> "
                char_key("z", key::Code::KeyZ, cmd_mod, None), // undo restores "foo -> "
            ],
        );
        assert_eq!(value, "foo -> ");

        let (value, _) = run_field(
            "foo -> ",
            false,
            false,
            vec![
                named_key(key::Named::Backspace, word_mod), // removes "-> " -> "foo "
                char_key("z", key::Code::KeyZ, cmd_mod, None), // undo -> "foo -> "
                char_key("z", key::Code::KeyZ, cmd_mod | Modifiers::SHIFT, None), // redo -> "foo "
            ],
        );
        assert_eq!(value, "foo ");

        // 2. Ctrl+Delete from start, Home/End, Ctrl+Left/Right with Shift, selection deletion, edges.
        let (value, _) = run_field(
            "   foo(bar) baz",
            false,
            false,
            vec![
                named_key(key::Named::Home, Modifiers::empty()),
                named_key(key::Named::Backspace, word_mod), // at start: no-op
                named_key(key::Named::Delete, word_mod),    // removes "   foo"
                named_key(key::Named::Delete, word_mod),    // removes "("
                named_key(key::Named::End, Modifiers::empty()),
                named_key(key::Named::Delete, word_mod), // at end: no-op
                named_key(key::Named::ArrowLeft, word_mod | Modifiers::SHIFT), // select "baz"
                named_key(key::Named::Backspace, word_mod), // deletes only selection "baz"
            ],
        );
        assert_eq!(value, "bar) ");

        // 3. Ctrl+A + Ctrl+Backspace deletes whole selection.
        let (value, _) = run_field(
            "alpha beta gamma",
            false,
            false,
            vec![
                char_key("a", key::Code::KeyA, cmd_mod, None),
                named_key(key::Named::Backspace, word_mod),
            ],
        );
        assert_eq!(value, "");

        // 4. Tab and Ctrl+Tab without on_tab must NOT lock the field read-only.
        let (value, submits) = run_field(
            "hello world",
            false,
            false,
            vec![
                named_key(key::Named::Tab, Modifiers::empty()),
                named_key(key::Named::Tab, Modifiers::CTRL),
                named_key(key::Named::Backspace, word_mod),
                char_key("!", key::Code::Digit1, Modifiers::empty(), Some("!")),
                named_key(key::Named::Enter, Modifiers::CTRL), // ignored
                named_key(key::Named::Enter, Modifiers::empty()), // submits
            ],
        );
        assert_eq!(value, "hello !");
        assert_eq!(submits, vec!["hello !".to_owned()]);

        // 5. Masked field: Ctrl+Backspace clears to start, Ctrl+Left jumps to start,
        //    and Ctrl+Z does not retain or restore masked secrets.
        let (value, _) = run_field(
            "secret pass phrase",
            true,
            false,
            vec![
                named_key(key::Named::Backspace, word_mod),
                char_key("z", key::Code::KeyZ, cmd_mod, None),
            ],
        );
        assert_eq!(value, "");

        let (value, _) = run_field(
            "secret pass",
            true,
            false,
            vec![
                named_key(key::Named::ArrowLeft, word_mod), // jumps to 0
                named_key(key::Named::Delete, word_mod),    // clears to end
            ],
        );
        assert_eq!(value, "");

        // 6. keeps_lines stops at newlines rather than crossing into prior lines.
        let (value, _) = run_field(
            "first\n   ",
            false,
            true,
            vec![named_key(key::Named::Backspace, word_mod)],
        );
        assert_eq!(value, "first\n");

        // 7. iced_widget::text_input: Ctrl+X with no selection must not delete a character.
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let iced_id = Id::new("iced-text-input-cut-test");
        let bounds = Size::new(400.0, 60.0);
        let mut iced_value = "abcdef".to_owned();
        let build_iced = |value: &str,
                          cache: Cache,
                          renderer: &mut Renderer|
         -> UserInterface<'static, Msg, Theme, Renderer> {
            UserInterface::build(
                Element::from(
                    cosmic::iced::widget::text_input::<Msg, Theme, Renderer>("Input", value)
                        .id(iced_id.clone())
                        .on_input(Msg::Input),
                ),
                bounds,
                cache,
                renderer,
            )
        };
        let mut ui = build_iced(&iced_value, Cache::new(), &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(iced_id.clone()),
        );
        for event in [
            named_key(key::Named::Home, Modifiers::empty()),
            char_key("x", key::Code::KeyX, cmd_mod, None),
        ] {
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&event),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            if !messages.is_empty() {
                let cache = ui.into_cache();
                for message in messages {
                    if let Msg::Input(next) = message {
                        iced_value = next;
                    }
                }
                ui = build_iced(&iced_value, cache, &mut renderer);
            }
        }
        assert_eq!(iced_value, "abcdef");
    }
}
