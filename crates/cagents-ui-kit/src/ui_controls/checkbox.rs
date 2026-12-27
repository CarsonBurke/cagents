//! The shell's checkbox: a small tile without an outline that fills with the
//! accent once it is checked.
//!
//! Every checkbox in the application is this one, with its label in a form
//! or a dialog, on its own as a file's Viewed mark or a list's selection, and
//! read-only for a task in an answer. A choice therefore looks and behaves
//! the same wherever it is made: Tab reaches it, Space and Enter change it,
//! and assistive technology hears its state and can press it.

use std::borrow::Cow;

use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Event, Length, Point, Rectangle, Size,
        advanced::{
            Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
            text::{self, LineHeight, Wrapping, paragraph},
            widget::{Id, Operation, Tree, operation::Focusable, text as label, tree},
        },
        keyboard, touch,
    },
};
use iced_accessibility::{
    A11yTree, IdEq,
    accesskit::{Action, ActionRequest, Node, Rect, Role, Toggled},
};

use crate::{
    design::{self, space},
    interaction::TipBody,
};

pub(super) mod tile;

use tile::{Access, Look, Motion, Place, Pointer};

/// What a checkbox shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckState {
    #[default]
    Unchecked,
    /// Some of what it stands for is checked and some is not.
    Mixed,
    Checked,
}

impl CheckState {
    /// The state of a checkbox that stands for `total` others while
    /// `selected` of them are checked. One that stands for none is unchecked.
    pub fn of(selected: usize, total: usize) -> Self {
        if selected == 0 {
            Self::Unchecked
        } else if selected < total {
            Self::Mixed
        } else {
            Self::Checked
        }
    }
}

impl From<bool> for CheckState {
    fn from(checked: bool) -> Self {
        if checked {
            Self::Checked
        } else {
            Self::Unchecked
        }
    }
}

impl From<CheckState> for Toggled {
    fn from(state: CheckState) -> Self {
        match state {
            CheckState::Unchecked => Self::False,
            CheckState::Mixed => Self::Mixed,
            CheckState::Checked => Self::True,
        }
    }
}

/// The text a label is set in, and the space between it and its tile.
#[derive(Clone, Copy)]
struct Label {
    size: f32,
    line: f32,
    gap: f32,
}

/// A checkbox, built with [`field::checkbox`](super::field::checkbox).
///
/// With a [`label`](Self::label) all of it is the target, tile and words
/// alike. Without one it is a target the size of an icon button with the tile
/// in its middle, and needs a [`name`](Self::name) for assistive technology.
/// It is disabled until it is told what a press does.
pub struct Checkbox<'a, Message> {
    id: Id,
    state: CheckState,
    on_press: Option<Message>,
    read_only: bool,
    quiet: bool,
    label: Option<Cow<'a, str>>,
    name: Option<Cow<'a, str>>,
    description: Option<Cow<'a, str>>,
    width: Length,
    wrapping: Wrapping,
    size: f32,
    text: Label,
}

impl<'a, Message> Checkbox<'a, Message> {
    pub(super) fn new(state: impl Into<CheckState>) -> Self {
        Self {
            id: Id::unique(),
            state: state.into(),
            on_press: None,
            read_only: false,
            quiet: false,
            label: None,
            name: None,
            description: None,
            width: Length::Shrink,
            wrapping: Wrapping::default(),
            size: tile::SIZE,
            text: Label {
                size: design::text_body(),
                line: design::line_body(),
                gap: space::S,
            },
        }
    }

    /// The words beside the tile, which name it unless [`Self::name`] does.
    pub fn label(mut self, label: impl Into<Cow<'a, str>>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// What assistive technology calls it, where its label is an abbreviation
    /// or it has none. Say what is checked, the same in every state: the
    /// state is announced beside it.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// What assistive technology adds to its name, such as why it is disabled.
    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// The message a press sends, from whether it leaves the tile checked. A
    /// mixed one becomes checked.
    pub fn on_toggle(self, message: impl FnOnce(bool) -> Message) -> Self {
        self.on_toggle_maybe(Some(message))
    }

    /// [`Self::on_toggle`], or a disabled checkbox for `None`.
    pub fn on_toggle_maybe(self, message: Option<impl FnOnce(bool) -> Message>) -> Self {
        let checks = self.state != CheckState::Checked;
        self.on_press_maybe(message.map(|message| message(checks)))
    }

    /// The message a press sends, for one whose state is not all that decides
    /// what the press does.
    pub fn on_press(self, message: Message) -> Self {
        self.on_press_maybe(Some(message))
    }

    /// [`Self::on_press`], or a disabled checkbox for `None`.
    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// A state that is reported here and set elsewhere, such as a task in an
    /// answer. It is [`quiet`](Self::quiet), no target of its own, and the
    /// keyboard passes it over; it isn't disabled, which would say it could
    /// be changed another time.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self.quiet()
    }

    /// Keeps the tile in the surface's own ink however it is checked, for a
    /// state nobody chose here, such as one that isn't known yet.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// Set in caption text, with a tile a step smaller to match, beside other
    /// captions.
    pub fn caption(mut self) -> Self {
        self.size = f32::from(design::LEADING_ICON_SIZE);
        self.text = Label {
            size: design::text_caption(),
            line: design::line_caption(),
            gap: space::XS + space::XXS,
        };
        self
    }

    /// The tile's side, for one that scales with the text it is set in.
    pub fn size(mut self, side: f32) -> Self {
        self.size = side;
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Breaks a word of the label that is too long for a line, for one that
    /// holds a name somebody chose, such as a branch's.
    pub fn break_words(mut self) -> Self {
        self.wrapping = Wrapping::WordOrGlyph;
        self
    }

    /// Lets focus be sent to it.
    pub fn id(mut self, id: Id) -> Self {
        self.id = id;
        self
    }

    /// The checkbox under a tooltip that says what a press does, and by which
    /// shortcut. Assistive technology hears the same after its name.
    pub fn tip(mut self, tip: impl Into<TipBody<'a>>) -> Element<'a, Message>
    where
        Message: Clone + 'a,
    {
        let tip = tip.into();
        // A disabled one shows no tooltip, having nothing to offer.
        if self.description.is_none() && self.message().is_some() {
            let name = self.name.as_deref().or(self.label.as_deref());
            let title = Some(tip.title()).filter(|title| name != Some(*title));
            let said: Vec<_> = title
                .map(str::to_owned)
                .into_iter()
                .chain(tip.description())
                .collect();
            self.description = (!said.is_empty()).then(|| said.join("\n").into());
        }
        crate::interaction::tooltip(self, tip)
    }

    /// What a press sends, if it can be pressed.
    fn message(&self) -> Option<&Message> {
        self.on_press.as_ref().filter(|_| !self.read_only)
    }

    fn access(&self) -> Access {
        if self.read_only {
            Access::ReadOnly
        } else if self.on_press.is_some() {
            Access::Ready
        } else {
            Access::Disabled
        }
    }

    fn look(&self, state: &State, bounds: Rectangle, cursor: mouse::Cursor) -> Look {
        let access = self.access();
        let over = access == Access::Ready && cursor.is_over(bounds);
        Look {
            state: self.state,
            access,
            pointer: match (over, state.pressed) {
                (true, true) => Pointer::Down,
                (true, false) if !state.touched => Pointer::Over,
                _ => Pointer::Away,
            },
            quiet: self.quiet,
        }
    }

    /// Handles `event`, but for what it changes about the tile's look.
    fn handle(
        &self,
        state: &mut State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) where
        Message: Clone,
    {
        touched(&mut state.touched, event);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                state.focus.put_away(shell);
                if self.message().is_some() && cursor.is_over(bounds) {
                    state.pressed = true;
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerLifted { .. }) => {
                if std::mem::take(&mut state.pressed)
                    && let Some(message) = self.message()
                {
                    if cursor.is_over(bounds) {
                        shell.publish(message.clone());
                    }
                    shell.capture_event();
                }
            }
            Event::Touch(touch::Event::FingerLost { .. })
            | Event::Mouse(mouse::Event::CursorLeft) => state.pressed = false,
            Event::Keyboard(_) if state.focus.held() => {
                if let Some(message) = self.message()
                    && let Some(first) = toggle_key(event)
                {
                    if first {
                        shell.publish(message.clone());
                    }
                    shell.capture_event();
                }
            }
            Event::A11y(id, ActionRequest { action, .. }) if IdEq::eq(id, &self.id) => {
                if *action == Action::Click
                    && let Some(message) = self.message()
                {
                    shell.publish(message.clone());
                }
                shell.capture_event();
            }
            _ => {}
        }
    }
}

/// Keeps `touched` at whether the pointer was last a finger. One lifted off a
/// checkbox leaves the pointer where it was, and hovers nothing.
pub(super) fn touched(touched: &mut bool, event: &Event) {
    match event {
        Event::Touch(_) => *touched = true,
        Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::ButtonPressed(_)) => {
            *touched = false;
        }
        _ => {}
    }
}

/// Whether `event` changes the checkbox the keyboard is on: Space does, as
/// everywhere, and Enter, which presses the shell's other controls, but not a
/// chord of either. `Some(false)` is a key still held down, which has changed
/// it once already, here or in the control it went down on.
pub(super) fn toggle_key(event: &Event) -> Option<bool> {
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        return None;
    };
    let toggles = match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::Enter) => true,
        keyboard::Key::Character(character) => character == " ",
        _ => false,
    };
    (toggles && modifiers.is_empty()).then_some(!repeat)
}

/// A checkbox as assistive technology meets it, but for its name.
pub(super) fn announced(state: CheckState, access: Access, bounds: Rectangle) -> Node {
    let mut node = Node::new(Role::CheckBox);
    node.set_bounds(Rect::new(
        f64::from(bounds.x),
        f64::from(bounds.y),
        f64::from(bounds.x + bounds.width),
        f64::from(bounds.y + bounds.height),
    ));
    node.set_toggled(state.into());
    match access {
        Access::Ready => {
            node.add_action(Action::Focus);
            node.add_action(Action::Click);
        }
        Access::Disabled => node.set_disabled(),
        Access::ReadOnly => node.set_read_only(),
    }
    node
}

#[derive(Default)]
struct State {
    label: paragraph::Plain<<Renderer as text::Renderer>::Paragraph>,
    focus: Focus,
    pressed: bool,
    touched: bool,
    motion: Motion,
}

/// Whether the keyboard is on a checkbox.
#[derive(Default)]
pub(super) struct Focus(bool);

impl Focus {
    pub(super) fn held(&self) -> bool {
        self.0
    }

    /// Lets go of it at a press anywhere: its ring is for the keyboard.
    pub(super) fn put_away<Message>(&mut self, shell: &mut Shell<'_, Message>) {
        if std::mem::take(&mut self.0) {
            shell.request_redraw();
        }
    }

    /// Shows `operation` the checkbox `id`, a Tab stop while it is `ready`.
    pub(super) fn offer(
        &mut self,
        ready: bool,
        id: &Id,
        bounds: Rectangle,
        operation: &mut dyn Operation,
    ) {
        if ready {
            operation.focusable(Some(id), bounds, self);
        } else {
            operation.focusable(Some(id), bounds, &mut Disabled(self));
        }
    }
}

impl Focusable for Focus {
    fn is_focused(&self) -> bool {
        self.0
    }

    fn focus(&mut self) {
        self.0 = true;
    }

    fn unfocus(&mut self) {
        self.0 = false;
    }
}

/// The focus of a disabled checkbox, which Tab passes over. One disabled while
/// it holds focus keeps it, so the keyboard doesn't lose its place.
struct Disabled<'a>(&'a mut Focus);

impl Focusable for Disabled<'_> {
    fn is_focused(&self) -> bool {
        self.0.is_focused()
    }

    fn focus(&mut self) {
        self.0.focus();
    }

    fn unfocus(&mut self) {
        self.0.unfocus();
    }

    fn is_focus_stop(&self) -> bool {
        false
    }
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for Checkbox<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let tile = layout::Node::new(Size::new(self.size, self.size));
        let Some(words) = self.label.as_deref() else {
            let target = if self.read_only {
                self.size
            } else {
                design::PRIMARY_CONTROL_SIZE
            };
            let size = limits.resolve(self.width, Length::Shrink, Size::new(target, target));
            let tile = tile.move_to(Point::new(
                (size.width - self.size) / 2.0,
                (size.height - self.size) / 2.0,
            ));
            return layout::Node::with_children(size, vec![tile]);
        };
        let start = self.size + self.text.gap;
        let label = label::layout(
            &mut tree.state.downcast_mut::<State>().label,
            renderer,
            &limits.width(self.width).shrink(Size::new(start, 0.0)),
            words,
            label::Format {
                width: self.width,
                size: Some(self.text.size.into()),
                line_height: LineHeight::Absolute(self.text.line.into()),
                wrapping: self.wrapping,
                ..label::Format::default()
            },
        );
        // A label that wraps keeps its tile on the first line.
        let middle = self.size.max(self.text.line) / 2.0;
        let label = label.move_to(Point::new(start, middle - self.text.line / 2.0));
        let tile = tile.move_to(Point::new(0.0, middle - self.size / 2.0));
        let words = label.bounds();
        let height = (words.y + words.height).max(tile.bounds().y + self.size);
        layout::Node::with_children(Size::new(start + words.width, height), vec![tile, label])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if !self.read_only {
            let ready = self.message().is_some();
            let focus = &mut tree.state.downcast_mut::<State>().focus;
            focus.offer(ready, &self.id, layout.bounds(), operation);
        }
        if let (Some(words), Some(label)) = (&self.label, layout.children().nth(1)) {
            operation.text(None, label.bounds(), words);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        self.handle(state, event, bounds, cursor, shell);
        let look = self.look(state, bounds, cursor);
        state.motion.follow(Some(look), event, shell);
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.access() == Access::Ready && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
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
        let bounds = layout.bounds();
        if !bounds.intersects(viewport) {
            return;
        }
        let state = tree.state.downcast_ref::<State>();
        let mut parts = layout.children();
        if let Some(tile) = parts.next() {
            tile::draw(
                renderer,
                theme,
                Place {
                    bounds: tile.bounds(),
                    offset: layout.virtual_offset(),
                    scale: style.scale_factor as f32,
                },
                self.look(state, bounds, cursor),
                &state.motion,
                state.focus.held(),
                viewport,
            );
        }
        if let Some(label) = parts.next() {
            label::draw(
                renderer,
                style,
                label.bounds(),
                state.label.raw(),
                label::Style {
                    color: (self.access() == Access::Disabled)
                        .then(|| design::disabled_color(theme)),
                    ..label::Style::default()
                },
                viewport,
            );
        }
    }

    fn a11y_nodes(&self, layout: Layout<'_>, _tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        let bounds = layout.bounds() - layout.virtual_offset();
        let mut node = announced(self.state, self.access(), bounds);
        if let Some(name) = self.name.as_deref().or(self.label.as_deref()) {
            node.set_label(name);
        }
        if let Some(description) = self.description.as_deref() {
            node.set_description(description);
        }
        A11yTree::leaf(node, self.id.clone())
    }
}

/// A checkbox's tile alone, for a control that is pressed as one itself. It
/// takes the accent once checked, being someone's choice.
pub(super) fn mark<'a, Message: Clone + 'a>(checked: bool) -> Element<'a, Message> {
    Checkbox {
        quiet: false,
        ..Checkbox::new(checked).read_only()
    }
    .into()
}

impl<'a, Message: Clone + 'a> From<Checkbox<'a, Message>> for Element<'a, Message> {
    fn from(checkbox: Checkbox<'a, Message>) -> Self {
        Self::new(checkbox)
    }
}

#[cfg(test)]
mod tests;
