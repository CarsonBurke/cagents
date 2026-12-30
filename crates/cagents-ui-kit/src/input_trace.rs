//! What the window last saw of the pointer and the keyboard, whichever widget
//! or overlay the input went to.
//!
//! A widget sees only the events that reach it. An overlay that captures the
//! pointer - an open context menu - keeps every motion over it from the
//! widgets beneath, so a widget that remembered its own last pointer sample
//! would still hold the one from before the menu opened. A key that a focused
//! input or a global shortcut captures never reaches the workspace at all.
//! [`observe`] wraps the window's content so that an [`InputTrace`] records
//! both whichever way they went: ahead of the content when they reach it, and
//! from within the overlays when those take them first.
//!
//! For a chord it also records where the keyboard was, since the sidebar or an
//! inspector can have it while the workspace still has a focused pane: a
//! [`sidebar`] and an [`inspector`] are marked as such where they are drawn.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::LazyLock,
};

use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, input_method, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation},
};
use cosmic::iced::core::id::{IdEq, Internal};
use cosmic::iced::{
    Event, Length, Point, Rectangle, Size, Vector, keyboard, mouse, time::Instant, touch, window,
};
use cosmic::{Element, Renderer, Theme};

/// How long the pointer must stay over a resize handle, or a dragged pane
/// over a drop position, before it is highlighted. Passing over one on the
/// way somewhere else shows nothing; a press or a release still acts at
/// once.
pub const HIGHLIGHT_DWELL: std::time::Duration = std::time::Duration::from_millis(200);

thread_local! {
    /// Whether the pointer was over a resize handle at the motion before
    /// the latest, and at the latest; see [`mark_on_resize_handle`].
    static ON_RESIZE_HANDLE: Cell<(bool, bool)> = const { Cell::new((false, false)) };
    /// Whether a resize handle took the press being delivered; see
    /// [`mark_press_on_resize_handle`].
    static RESIZE_PRESS: Cell<bool> = const { Cell::new(false) };
    /// How often a press of a button has ended in the window; see [`Press`].
    static ENDS: Cell<Ends> = const { Cell::new(Ends { left: 0, others: 0 }) };
    static TOUCHES: RefCell<Touches> =
        const { RefCell::new(Touches { begun: 0, down: Vec::new() }) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Ends {
    left: u64,
    others: u64,
}

/// The fingers on the window, each with the number of its touch, since one
/// that comes back may have the id it had before.
struct Touches {
    begun: u64,
    down: Vec<(touch::Finger, u64)>,
}

impl Touches {
    fn number_of(&self, finger: touch::Finger) -> Option<u64> {
        let touch = self.down.iter().find(|(down, _)| *down == finger)?;
        Some(touch.1)
    }

    /// Follows the fingers. An overlay and the content beneath it can both see
    /// one event.
    fn note(&mut self, event: &touch::Event) {
        match event {
            touch::Event::FingerPressed { id, .. } if self.number_of(*id).is_none() => {
                self.begun += 1;
                self.down.push((*id, self.begun));
            }
            touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. } => {
                self.down.retain(|(down, _)| down != id);
            }
            _ => {}
        }
    }
}

/// A press of a button or a finger that a widget saw begin, for one that
/// behaves differently until it ends.
///
/// The release need not reach that widget: an overlay may capture it, or the
/// press may have moved the widget out of view. One that waited for it alone
/// would stay as it was during the press, until the next press and release
/// there. [`observe`] sees every release, so the widget can also ask.
///
/// Overlays are told of a whole batch of events before the widgets beneath
/// them, so the end can be known here just before the widget is told of it. A
/// widget that acts on the release itself asks only as a frame is drawn, when
/// everything has been delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Press(Pressed);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pressed {
    /// With how often a press of the button had ended before.
    Button(mouse::Button, u64),
    /// With the number of the touch.
    Finger(touch::Finger, u64),
}

impl Press {
    /// The press of `button` being delivered.
    #[must_use]
    pub fn begin(button: mouse::Button) -> Self {
        Self(Pressed::Button(button, Self::ends(button)))
    }

    /// The press that `event`, which is being delivered, begins.
    #[must_use]
    pub fn begun_by(event: &Event) -> Option<Self> {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(button)) => Some(Self::begin(*button)),
            Event::Touch(touch::Event::FingerPressed { id, .. }) => {
                let touch = TOUCHES.with_borrow(|touches| touches.number_of(*id))?;
                Some(Self(Pressed::Finger(*id, touch)))
            }
            _ => None,
        }
    }

    /// Whether the button was let go or the finger lifted since, or the window
    /// lost focus, after which it may not be told of the release.
    #[must_use]
    pub fn has_ended(&self) -> bool {
        match self.0 {
            Pressed::Button(button, ends) => Self::ends(button) != ends,
            Pressed::Finger(finger, touch) => {
                TOUCHES.with_borrow(|touches| touches.number_of(finger)) != Some(touch)
            }
        }
    }

    fn ends(button: mouse::Button) -> u64 {
        let ends = ENDS.get();
        if button == mouse::Button::Left {
            ends.left
        } else {
            ends.others
        }
    }

    /// Notes the touch that `event` begins and the presses that it ends.
    fn note(event: &Event) {
        let (left, others) = match event {
            Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                let left = *button == mouse::Button::Left;
                (left, !left)
            }
            Event::Touch(event) => {
                TOUCHES.with_borrow_mut(|touches| touches.note(event));
                return;
            }
            Event::Window(window::Event::Unfocused) => {
                TOUCHES.with_borrow_mut(|touches| touches.down.clear());
                (true, true)
            }
            _ => return,
        };
        let ends = ENDS.get();
        ENDS.set(Ends {
            left: ends.left + u64::from(left),
            others: ends.others + u64::from(others),
        });
    }
}

/// Called by a resize handle that the latest pointer motion is over, or that a
/// frame finds under the pointer, so hover activation leaves the panes beside
/// it alone while the pointer rests on it.
pub fn mark_on_resize_handle() {
    ON_RESIZE_HANDLE.with(|cell| {
        let (previous, _) = cell.get();
        cell.set((previous, true));
    });
}

/// Called by a resize handle as a frame finds that it moved away from under a
/// pointer that stayed still, so the next press there is for what took its
/// place.
pub fn unmark_on_resize_handle() {
    ON_RESIZE_HANDLE.with(|cell| cell.set((cell.get().0, false)));
}

/// Called by a resize handle that takes a press. Resizing chooses nothing, so
/// [`observe`] then leaves the keyboard with the control that had it, which
/// lets go of it on any press elsewhere.
pub fn mark_press_on_resize_handle() {
    RESIZE_PRESS.set(true);
}

/// Whether `event` is a press on a resize handle beside the field at `bounds`.
/// The field ignores it: a press elsewhere takes the keyboard from it, and
/// giving that back would lose its caret and selection.
#[must_use]
pub fn resizes_beside(event: &Event, bounds: Rectangle, cursor: mouse::Cursor) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    ) && on_resize_handle()
        && !cursor.is_over(bounds)
}

/// Whether the latest pointer motion was over a resize handle. Complete once
/// every widget has seen that motion, such as when the next frame is drawn.
#[must_use]
pub fn on_resize_handle() -> bool {
    ON_RESIZE_HANDLE.with(|cell| cell.get().1)
}

/// Whether the motion before the latest was over a resize handle, which a
/// widget may read while the latest is still being delivered.
#[must_use]
pub fn was_on_resize_handle() -> bool {
    ON_RESIZE_HANDLE.with(|cell| cell.get().0)
}

/// Where the keyboard is, as far as shortcuts care.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyboardPlace {
    /// The focused pane, or a control elsewhere that leaves it the keys.
    #[default]
    Pane,
    /// A text field in the sidebar.
    SidebarField,
    /// A text field in a pane's inspector.
    InspectorField,
    /// Any other control in a pane's inspector.
    InspectorControl,
}

impl KeyboardPlace {
    /// Whether a text field outside the pane has the keyboard.
    #[must_use]
    pub fn in_field(self) -> bool {
        matches!(self, Self::SidebarField | Self::InspectorField)
    }

    /// Whether a control in a pane's inspector has the keyboard.
    #[must_use]
    pub fn in_inspector(self) -> bool {
        matches!(self, Self::InspectorField | Self::InspectorControl)
    }
}

static SIDEBAR: LazyLock<Id> = LazyLock::new(|| Id::new("keyboard-place.sidebar"));
static SIDEBAR_POPOVER: LazyLock<Id> = LazyLock::new(|| Id::new("keyboard-place.sidebar-popover"));
/// What the ids of inspectors begin with; the pane follows. Several panes show
/// theirs at once, and an id names one widget in the window.
const INSPECTOR: &str = "keyboard-place.inspector.";

/// Marks `content` as the sidebar, for [`InputTrace::keyboard`].
pub fn sidebar<'a, Message: 'static>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    cosmic::widget::id_container(content, SIDEBAR.clone()).into()
}

/// Marks `content`, which the sidebar draws in a popover over the window, as
/// part of the sidebar, for [`InputTrace::keyboard`].
pub fn sidebar_popover<'a, Message: 'static>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    cosmic::widget::id_container(content, SIDEBAR_POPOVER.clone()).into()
}

/// Marks `content` as the inspector of `pane`, for [`InputTrace::keyboard`].
pub fn inspector<'a, Message: 'static>(
    pane: impl std::fmt::Display,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    cosmic::widget::id_container(content, Id::new(format!("{INSPECTOR}{pane}"))).into()
}

/// The place a text field is in when it is in the part of the window marked
/// `id`.
fn marked(id: &Id) -> Option<KeyboardPlace> {
    if matches!(&id.0, Internal::Custom(_, name) if name.starts_with(INSPECTOR)) {
        return Some(KeyboardPlace::InspectorField);
    }
    [&*SIDEBAR, &*SIDEBAR_POPOVER]
        .into_iter()
        .any(|part| IdEq::eq(&id.0, &part.0))
        .then_some(KeyboardPlace::SidebarField)
}

/// Handed to an operation by a text editor right after it reports itself as a
/// control, as a single-line field reports itself as a text input.
pub(crate) struct EditorMarker;

/// Finds which marked part of the window has the keyboard, and whether in a
/// text field.
#[derive(Default)]
struct FindKeyboard {
    /// The part the next traversal enters, and the one being walked, as the
    /// place a text field in it is.
    entering: Option<KeyboardPlace>,
    within: Option<KeyboardPlace>,
    /// Whether the control walked last has the keyboard. A text field reports
    /// itself as a control first.
    focused: bool,
    place: KeyboardPlace,
    /// Whether any editable text field in the window (including inside a pane)
    /// has the keyboard.
    text_field: bool,
}

impl FindKeyboard {
    /// The control walked last is a text field.
    fn field(&mut self) {
        if std::mem::take(&mut self.focused) {
            self.text_field = true;
            if let Some(field) = self.within {
                self.place = field;
            }
        }
    }
}

impl Operation for FindKeyboard {
    fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
        self.entering = id.filter(|_| self.within.is_none()).and_then(marked);
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let entered = self.entering.take();
        if entered.is_some() {
            self.within = entered;
        }
        operate(self);
        if entered.is_some() {
            self.within = None;
        }
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.focused = state.is_focused();
        if self.focused && self.within == Some(KeyboardPlace::InspectorField) {
            self.place = KeyboardPlace::InspectorControl;
        }
    }

    fn text_input(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _state: &mut dyn operation::TextInput,
    ) {
        self.field();
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if state.is::<EditorMarker>() {
            self.field();
        }
    }
}

/// Finds whether a control outside every pane has the keyboard.
#[derive(Default)]
struct FindOutsidePanes {
    /// Whether the next traversal enters a pane, and whether one is being
    /// walked.
    entering: bool,
    within: bool,
    outside: bool,
}

impl Operation for FindOutsidePanes {
    fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
        self.entering = id.is_some_and(|id| {
            matches!(&id.0, Internal::Custom(_, name)
                if name.starts_with(crate::workspace_widget::CARD_ID))
        });
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let around = self.within;
        self.within |= std::mem::take(&mut self.entering);
        operate(self);
        self.within = around;
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.outside |= !self.within && state.is_focused();
    }
}

/// Whether `event` presses Escape.
fn is_escape(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }
    )
}

/// Finds the control that has the keyboard, if it has an [`Id`] to give the
/// keyboard back by. Text pressed to select it is none: given the keyboard, it
/// would draw a ring that nobody on the pointer asked for.
#[derive(Default)]
struct Held(Option<Id>);

impl Operation for Held {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if self.0.is_none() && state.is_focused() && state.is_control() {
            self.0 = id.cloned();
        }
    }
}

/// Which controls have the keyboard, in the order they are visited.
#[derive(Default)]
struct Focused(Vec<bool>);

impl Operation for Focused {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.0.push(state.is_focused());
    }
}

/// Leaves the keyboard with what a press gave it to alone.
struct KeepPressed {
    before: Vec<bool>,
    after: Vec<bool>,
    visited: usize,
}

impl KeepPressed {
    /// What to do about a press that found the controls `before` with the
    /// keyboard and left `after` with it. `None` when it gave the keyboard to
    /// nothing, as one on a menu's control does, or took it off the others.
    fn new(before: Vec<bool>, after: Vec<bool>) -> Option<Self> {
        let given = before.len() == after.len()
            && before
                .iter()
                .zip(&after)
                .any(|(before, after)| !before && *after);
        let kept = before
            .iter()
            .zip(&after)
            .any(|(before, after)| *before && *after);
        (given && kept).then_some(Self {
            before,
            after,
            visited: 0,
        })
    }
}

impl Operation for KeepPressed {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let place = self.visited;
        self.visited += 1;
        match (self.before.get(place), self.after.get(place)) {
            (Some(true), Some(true)) => state.unfocus(),
            // One inside a control that just let go of it.
            (Some(false), Some(true)) if !state.is_focused() => state.focus(),
            _ => {}
        }
    }
}

/// Whether `event` presses a key a shortcut may be on, which plain typing is
/// not.
fn may_be_shortcut(event: &keyboard::Event) -> bool {
    use keyboard::{Key, key::Named};
    matches!(
        event,
        keyboard::Event::KeyPressed { key, modifiers, .. }
            if modifiers.control()
                || modifiers.alt()
                || modifiers.logo()
                || matches!(
                    key,
                    Key::Named(
                        Named::F1
                            | Named::F2
                            | Named::F3
                            | Named::F4
                            | Named::F5
                            | Named::F6
                            | Named::F7
                            | Named::F8
                            | Named::F9
                            | Named::F10
                            | Named::F11
                            | Named::F12
                    )
                )
    )
}

/// A shared record of the window's latest input, kept by [`observe`].
///
/// Cloning shares the record. It is cheap to hand to every widget that reads
/// it, and costs one copy of a few words per recorded event.
#[derive(Clone, Default)]
pub struct InputTrace(Rc<Cell<Sample>>);

#[derive(Clone, Copy, Default)]
struct Sample {
    /// Window positions of the two latest pointer samples.
    previous: Option<Point>,
    current: Option<Point>,
    /// When a key, a mouse button or a finger was last pressed, or an input
    /// method last changed what it is composing.
    pressed: Option<Instant>,
    /// Whether an input method holds uncommitted text, which moving keyboard
    /// focus would take out from under the person writing it.
    composing: bool,
    /// Where the keyboard was at the latest press a shortcut may be on.
    keyboard: KeyboardPlace,
    /// Whether any editable text field in the window had the keyboard at the
    /// latest press a shortcut may be on.
    text_field: bool,
    /// Where an overlay that let that press through had the keyboard, until
    /// the content beneath gets it.
    in_overlay: Option<KeyboardPlace>,
    /// Whether an overlay that let that press through had the keyboard in an
    /// editable text field, until the content beneath gets it.
    in_overlay_field: bool,
    /// Whether the latest Escape was pressed on a control outside every pane.
    escaped_outside_panes: bool,
}

impl InputTrace {
    /// Records one event the window delivered.
    pub fn record(&self, event: &Event) {
        Press::note(event);
        let mut sample = self.0.get();
        match event {
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                // An overlay and the content beneath it can both see one
                // motion; it is still one sample.
                if sample.current == Some(*position) {
                    return;
                }
                sample.previous = sample.current;
                sample.current = Some(*position);
                ON_RESIZE_HANDLE.with(|cell| cell.set((cell.get().1, false)));
            }
            // Where the pointer comes back is no motion from where it left.
            Event::Mouse(mouse::Event::CursorLeft) => {
                ON_RESIZE_HANDLE.with(|cell| cell.set((false, false)));
                sample.previous = None;
                sample.current = None;
            }
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                sample.pressed = Some(Instant::now());
            }
            Event::Keyboard(press @ keyboard::Event::KeyPressed { .. }) => {
                sample.pressed = Some(Instant::now());
                if may_be_shortcut(press) {
                    sample.keyboard = KeyboardPlace::Pane;
                    sample.text_field = false;
                }
                if is_escape(press) {
                    sample.escaped_outside_panes = false;
                }
            }
            // An input method may consume the keys it composes from, so its
            // own events count as typing too.
            Event::InputMethod(event) => {
                sample.composing = match event {
                    input_method::Event::Preedit(text, _) => !text.is_empty(),
                    input_method::Event::Opened => sample.composing,
                    input_method::Event::Commit(_) | input_method::Event::Closed => false,
                };
                sample.pressed = Some(Instant::now());
            }
            _ => return,
        }
        self.0.set(sample);
    }

    /// The pointer's window position one motion before its latest, or `None`
    /// when the pointer has moved only once since it entered the window.
    ///
    /// Read while handling a motion, this is where that motion started.
    #[must_use]
    pub fn previous_position(&self) -> Option<Point> {
        self.0.get().previous
    }

    /// Whether an input method is composing text that it has not committed.
    #[must_use]
    pub fn composing(&self) -> bool {
        self.0.get().composing
    }

    /// Where the keyboard was when `event`, the latest press a shortcut may be
    /// on, arrived, before the press moved it. An overlay that is no marked
    /// part of the window and took the press, and any other event, is
    /// [`KeyboardPlace::Pane`].
    ///
    /// The application may read this once a few more keys have arrived. What
    /// is typed after the chord leaves its place as it was.
    #[must_use]
    pub fn keyboard(&self, event: &keyboard::Event) -> KeyboardPlace {
        if may_be_shortcut(event) {
            self.0.get().keyboard
        } else {
            KeyboardPlace::Pane
        }
    }

    /// Whether any editable text field in the window (sidebar, inspector,
    /// overlay, or inside a pane such as Find or a review comment box) had the
    /// keyboard when `event`, the latest press a shortcut may be on, arrived.
    #[must_use]
    pub fn in_text_field(&self, event: &keyboard::Event) -> bool {
        may_be_shortcut(event) && self.0.get().text_field
    }

    /// Whether the latest Escape was pressed on a control outside every pane,
    /// such as one of the toolbar or the sidebar, though the workspace has a
    /// focused pane all the while. Not when nothing had the keyboard.
    #[must_use]
    pub fn escaped_outside_panes(&self) -> bool {
        self.0.get().escaped_outside_panes
    }

    pub(crate) fn set_keyboard(&self, keyboard: KeyboardPlace, text_field: bool) {
        self.0.set(Sample {
            keyboard,
            text_field,
            in_overlay: None,
            in_overlay_field: false,
            ..self.0.get()
        });
    }

    fn set_in_overlay(&self, in_overlay: Option<KeyboardPlace>, in_overlay_field: bool) {
        self.0.set(Sample {
            in_overlay,
            in_overlay_field,
            ..self.0.get()
        });
    }

    /// Whether a key, a mouse button or a finger was pressed, or an input
    /// method composed, anywhere in the window at or after `instant`.
    #[must_use]
    pub fn pressed_since(&self, instant: Instant) -> bool {
        self.0
            .get()
            .pressed
            .is_some_and(|pressed| pressed >= instant)
    }
}

/// Records into `trace` every event the window delivers to `content` or to
/// any overlay it opens.
///
/// Wrap the window's whole content, and do so unconditionally: an event that
/// reaches only a part of the window outside the wrapper goes unrecorded, and
/// adding or removing the wrapper changes the shape of the widget tree.
pub fn observe<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    trace: &InputTrace,
) -> Element<'a, Message> {
    Element::new(Observed {
        content: content.into(),
        trace: trace.clone(),
    })
}

struct Observed<'a, Message> {
    content: Element<'a, Message>,
    trace: InputTrace,
}

impl<Message> Widget<Message, Theme, Renderer> for Observed<'_, Message> {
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
        // Before the content, so everything inside reads this event's sample
        // as the latest and the one before it as where the motion began.
        self.trace.record(event);
        if let Event::Keyboard(press) = event
            && may_be_shortcut(press)
        {
            let mut find = FindKeyboard::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut find,
            );
            let sample = self.trace.0.get();
            self.trace.set_keyboard(
                sample.in_overlay.unwrap_or(find.place),
                sample.in_overlay_field || find.text_field,
            );
        }
        // Before the content too, since a field gives the keyboard up on it.
        if matches!(event, Event::Keyboard(press) if is_escape(press)) {
            let mut find = FindOutsidePanes::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut find,
            );
            self.trace.0.set(Sample {
                escaped_outside_panes: find.outside,
                ..self.trace.0.get()
            });
        }
        let pressed = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. })
        );
        let mut before = Focused::default();
        if pressed {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut before,
            );
        }
        let mut held = Held::default();
        if pressed && on_resize_handle() {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut held,
            );
        }
        RESIZE_PRESS.set(false);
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
        if let Some(id) = held.0.filter(|_| RESIZE_PRESS.take()) {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut operation::focusable::focus::<()>(id),
            );
        }
        // A press the sidebar takes never reaches the panes, so what had the
        // keyboard there doesn't let go of it by itself.
        if pressed && shell.is_event_captured() && before.0.contains(&true) {
            let content = self.content.as_widget_mut();
            let mut after = Focused::default();
            content.operate(&mut tree.children[0], layout, renderer, &mut after);
            if let Some(mut keep) = KeepPressed::new(before.0, after.0) {
                content.operate(&mut tree.children[0], layout, renderer, &mut keep);
                shell.request_redraw();
            }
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

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(
                &mut tree.children[0],
                layout,
                renderer,
                viewport,
                translation,
            )
            .map(|content| ObservedOverlay::wrap(content, &self.trace))
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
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

/// Records the events an overlay receives, and those of every overlay nested
/// in it: the runtime hands an event to a nested overlay first and withholds
/// it from the parent once the nested one captures it.
struct ObservedOverlay<'a, Message> {
    content: overlay::Element<'a, Message, Theme, Renderer>,
    trace: InputTrace,
}

impl<'a, Message: 'a> ObservedOverlay<'a, Message> {
    fn wrap(
        content: overlay::Element<'a, Message, Theme, Renderer>,
        trace: &InputTrace,
    ) -> overlay::Element<'a, Message, Theme, Renderer> {
        overlay::Element::new(Box::new(Self {
            content,
            trace: trace.clone(),
        }))
    }
}

impl<Message> overlay::Overlay<Message, Theme, Renderer> for ObservedOverlay<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.content.as_overlay_mut().layout(renderer, bounds)
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.content
            .as_overlay()
            .draw(renderer, theme, style, layout, cursor);
    }

    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.content
            .as_overlay_mut()
            .operate(layout, renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        self.trace.record(event);
        let shortcut = matches!(event, Event::Keyboard(press) if may_be_shortcut(press));
        let mut find = FindKeyboard::default();
        if shortcut {
            self.content
                .as_overlay_mut()
                .operate(layout, renderer, &mut find);
        }
        self.content
            .as_overlay_mut()
            .update(event, layout, cursor, renderer, clipboard, shell);
        if !shortcut {
            return;
        }
        let sample = self.trace.0.get();
        let place = sample
            .in_overlay
            .or((find.place != KeyboardPlace::Pane).then_some(find.place));
        let text_field = sample.in_overlay_field || find.text_field;
        if shell.is_event_captured() {
            // The content beneath never gets it.
            self.trace
                .set_keyboard(place.unwrap_or_default(), text_field);
        } else {
            self.trace.set_in_overlay(place, text_field);
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_overlay()
            .mouse_interaction(layout, cursor, renderer)
    }

    fn overlay<'b>(
        &'b mut self,
        layout: Layout<'b>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let trace = self.trace.clone();
        self.content
            .as_overlay_mut()
            .overlay(layout, renderer)
            .map(|nested| ObservedOverlay::wrap(nested, &trace))
    }

    fn index(&self) -> f32 {
        self.content.as_overlay().index()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(x: f32) -> Event {
        Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(x, 0.0),
        })
    }

    #[test]
    fn a_motion_seen_twice_is_one_sample() {
        let trace = InputTrace::default();
        trace.record(&moved(1.0));
        trace.record(&moved(2.0));
        // The overlay saw it, and so did the content beneath.
        trace.record(&moved(2.0));
        assert_eq!(trace.previous_position(), Some(Point::new(1.0, 0.0)));

        trace.record(&Event::Mouse(mouse::Event::CursorLeft));
        trace.record(&moved(3.0));
        assert_eq!(trace.previous_position(), None, "a return is no motion");
    }

    #[test]
    fn a_press_ends_wherever_the_release_went() {
        use mouse::Button::{Left, Right};

        let trace = InputTrace::default();
        let release = |button| Event::Mouse(mouse::Event::ButtonReleased(button));
        trace.record(&release(Left));
        let (left, right) = (Press::begin(Left), Press::begin(Right));
        trace.record(&moved(1.0));
        assert!(!left.has_ended() && !right.has_ended());
        trace.record(&release(Right));
        assert!(!left.has_ended() && right.has_ended());
        trace.record(&release(Left));
        assert!(left.has_ended());

        let press = Press::begin(Left);
        // A selection goes on past the edge of the window.
        trace.record(&Event::Mouse(mouse::Event::CursorLeft));
        assert!(!press.has_ended());
        trace.record(&Event::Window(window::Event::Unfocused));
        assert!(press.has_ended());
    }

    #[test]
    fn a_touch_ends_with_its_own_finger() {
        let trace = InputTrace::default();
        let position = Point::ORIGIN;
        let [one, two] = [touch::Finger(1), touch::Finger(2)];
        let press = |id| {
            let event = Event::Touch(touch::Event::FingerPressed { id, position });
            // The overlay saw it, and so did the content beneath.
            trace.record(&event);
            trace.record(&event);
            Press::begun_by(&event).unwrap()
        };
        let (first, second) = (press(one), press(two));
        assert!(!first.has_ended() && !second.has_ended());
        trace.record(&Event::Touch(touch::Event::FingerLifted {
            id: one,
            position,
        }));
        assert!(first.has_ended() && !second.has_ended());
        let again = press(one);
        assert!(first.has_ended() && !again.has_ended());
        trace.record(&Event::Touch(touch::Event::FingerLost {
            id: two,
            position,
        }));
        assert!(second.has_ended() && !again.has_ended());
        trace.record(&Event::Window(window::Event::Unfocused));
        assert!(again.has_ended());
    }

    fn pressed(key: &str, modifiers: keyboard::Modifiers) -> keyboard::Event {
        let key = keyboard::Key::Character(key.into());
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    #[test]
    fn a_chord_is_placed_where_the_keyboard_was() {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable::focus};
        use cosmic::widget::{button, column, text_input};

        let ids: [Id; 7] = std::array::from_fn(|_| Id::unique());
        let [
            side_field,
            side_button,
            inspector_field,
            inspector_editor,
            inspector_button,
            other_inspector_field,
            pane_field,
        ] = &ids;
        let content = cosmic::iced::widget::text_editor::Content::new();
        let editor = crate::ui_controls::field::editor("Message", &content)
            .id(inspector_editor.clone())
            .on_action(|_| ());
        let field = |id: &Id| text_input("", "text").id(id.clone()).on_input(|_| ());
        let press = |id: &Id| button::text("Press").id(id.clone()).on_press(());
        let trace = InputTrace::default();
        let mut window = observe(
            column::with_children(vec![
                sidebar(column::with_children(vec![
                    field(side_field).into(),
                    press(side_button).into(),
                ])),
                field(pane_field).into(),
                inspector(
                    "left",
                    column::with_children(vec![
                        field(inspector_field).into(),
                        editor.into(),
                        press(inspector_button).into(),
                    ]),
                ),
                inspector("right", field(other_inspector_field)),
            ]),
            &trace,
        );
        // Panics when two widgets have one id: rebuilding the window would
        // keep the state of only one of them.
        drop(Tree::new(&window).take_all_named());
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut send = |id: &Id, event: &keyboard::Event| {
            window.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut focus::<()>(id.clone()),
            );
            window.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(event.clone()),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            trace.keyboard(event)
        };
        let chord = pressed("f", keyboard::Modifiers::CTRL);
        for (id, place) in [
            (side_field, KeyboardPlace::SidebarField),
            // The pane still reads the keys while a row beside it has focus.
            (side_button, KeyboardPlace::Pane),
            (inspector_field, KeyboardPlace::InspectorField),
            (inspector_editor, KeyboardPlace::InspectorField),
            (inspector_button, KeyboardPlace::InspectorControl),
            (other_inspector_field, KeyboardPlace::InspectorField),
            (pane_field, KeyboardPlace::Pane),
        ] {
            assert_eq!(send(id, &chord), place);
        }
        // Typing has no place, and leaves the chord before it where it was.
        assert_eq!(send(side_field, &chord), KeyboardPlace::SidebarField);
        assert_eq!(
            send(side_field, &pressed("f", keyboard::Modifiers::empty())),
            KeyboardPlace::Pane
        );
        assert_eq!(trace.keyboard(&chord), KeyboardPlace::SidebarField);
        // An overlay took this one.
        trace.record(&Event::Keyboard(chord.clone()));
        assert_eq!(trace.keyboard(&chord), KeyboardPlace::Pane);
    }

    #[test]
    fn in_text_field_distinguishes_pane_fields_and_editors_from_controls() {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable::focus};
        use cosmic::widget::{button, column, text_input};

        let ids: [Id; 6] = std::array::from_fn(|_| Id::unique());
        let [
            side_field,
            inspector_editor,
            inspector_button,
            pane_field,
            pane_editor,
            pane_button,
        ] = &ids;
        let inspector_content = cosmic::iced::widget::text_editor::Content::new();
        let pane_content = cosmic::iced::widget::text_editor::Content::new();
        let field = |id: &Id| text_input("", "text").id(id.clone()).on_input(|_| ());
        let press = |id: &Id| button::text("Press").id(id.clone()).on_press(());
        let trace = InputTrace::default();
        let mut window = observe(
            column::with_children(vec![
                sidebar(field(side_field)),
                field(pane_field).into(),
                crate::ui_controls::field::editor("Comment", &pane_content)
                    .id(pane_editor.clone())
                    .on_action(|_| ())
                    .into(),
                press(pane_button).into(),
                inspector(
                    "left",
                    column::with_children(vec![
                        crate::ui_controls::field::editor("Commit", &inspector_content)
                            .id(inspector_editor.clone())
                            .on_action(|_| ())
                            .into(),
                        press(inspector_button).into(),
                    ]),
                ),
            ]),
            &trace,
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut send = |id: &Id, event: &keyboard::Event| {
            window.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut focus::<()>(id.clone()),
            );
            window.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(event.clone()),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            trace.in_text_field(event)
        };
        let zoom = pressed("=", keyboard::Modifiers::COMMAND);
        for (id, expected) in [
            (side_field, true),
            (inspector_editor, true),
            (inspector_button, false),
            (pane_field, true),
            (pane_editor, true),
            (pane_button, false),
        ] {
            assert_eq!(send(id, &zoom), expected);
        }
        // Non-shortcut typing does not count as a chord in a text field, and
        // leaves the previous chord's sample intact.
        assert!(send(pane_editor, &zoom));
        assert!(!send(
            pane_editor,
            &pressed("a", keyboard::Modifiers::empty())
        ));
        assert!(trace.in_text_field(&zoom));
    }

    /// A press on a divider gives the keyboard back to the field that had it,
    /// and none to text pressed before to select it, though it has an ID too.
    #[test]
    fn a_divider_gives_the_keyboard_back_to_a_control_alone() {
        /// What has the keyboard, and whether it is a control.
        struct Holder(bool);
        impl operation::Focusable for Holder {
            fn is_focused(&self) -> bool {
                true
            }
            fn focus(&mut self) {}
            fn unfocus(&mut self) {}
            fn is_control(&self) -> bool {
                self.0
            }
        }

        let id = Id::unique();
        for (control, given) in [(true, Some(id.clone())), (false, None)] {
            let mut held = Held::default();
            held.focusable(
                Some(&id),
                Rectangle::with_size(Size::new(10.0, 10.0)),
                &mut Holder(control),
            );
            assert_eq!(held.0, given, "a control: {control}");
        }
    }

    /// Two controls: a row hands a press to both, taken or not, and `Deaf`
    /// keeps a taken one from the second, as the workspace does.
    #[test]
    fn a_press_leaves_the_keyboard_in_one_place() {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable::focus};
        use cosmic::widget::{column, text_input};

        struct Deaf<'a>(Element<'a, ()>);
        impl Widget<(), Theme, Renderer> for Deaf<'_> {
            fn size(&self) -> Size<Length> {
                self.0.as_widget().size()
            }
            fn children(&self) -> Vec<Tree> {
                vec![Tree::new(&self.0)]
            }
            fn layout(
                &mut self,
                tree: &mut Tree,
                renderer: &Renderer,
                limits: &layout::Limits,
            ) -> layout::Node {
                self.0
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
                self.0
                    .as_widget_mut()
                    .operate(&mut tree.children[0], layout, renderer, operation);
            }
            fn draw(
                &self,
                _tree: &Tree,
                _renderer: &mut Renderer,
                _theme: &Theme,
                _style: &renderer::Style,
                _layout: Layout<'_>,
                _cursor: mouse::Cursor,
                _viewport: &Rectangle,
            ) {
            }
        }

        let ids = [Id::unique(), Id::unique()];
        let field = |id: &Id| text_input("", "text").id(id.clone()).on_input(|_| ());
        let trace = InputTrace::default();
        let mut window = observe(
            column::with_children(vec![
                field(&ids[0]).into(),
                Element::new(Deaf(field(&ids[1]).into())),
            ]),
            &trace,
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let layout = Layout::new(&node);
        window.as_widget_mut().operate(
            &mut tree,
            layout,
            &renderer,
            &mut focus::<()>(ids[1].clone()),
        );
        // Below both, and then on the first.
        for (y, held) in [(390.0, [false, true]), (10.0, [true, false])] {
            window.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                layout,
                mouse::Cursor::Available(Point::new(20.0, y)),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            let mut focused = Focused::default();
            window
                .as_widget_mut()
                .operate(&mut tree, layout, &renderer, &mut focused);
            assert_eq!(focused.0, held);
        }
    }

    #[test]
    fn an_escape_is_known_to_be_outside_the_panes() {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable::focus};
        use cosmic::widget::{button, column, id_container, text_input};

        let ids: [Id; 4] = std::array::from_fn(|_| Id::unique());
        let [toolbar, field, in_pane, nowhere] = &ids;
        let trace = InputTrace::default();
        let mut window = observe(
            column::with_children(vec![
                button::text("New").id(toolbar.clone()).on_press(()).into(),
                sidebar(text_input("", "text").id(field.clone()).on_input(|_| ())),
                id_container(
                    column::with_children(vec![
                        button::text("Read").id(in_pane.clone()).on_press(()).into(),
                    ]),
                    crate::workspace_widget::card_widget_id(crate::model::CardId::new()),
                )
                .into(),
            ]),
            &trace,
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let named = keyboard::Key::Named(keyboard::key::Named::Escape);
        let mut escape = pressed("", keyboard::Modifiers::empty());
        if let keyboard::Event::KeyPressed {
            key, modified_key, ..
        } = &mut escape
        {
            *key = named.clone();
            *modified_key = named;
        }
        let mut send = |id: &Id, event: &keyboard::Event| {
            window.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut focus::<()>(id.clone()),
            );
            window.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(event.clone()),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            trace.escaped_outside_panes()
        };
        for (id, outside) in [
            (toolbar, true),
            (in_pane, false),
            // The field gives the keyboard up on the key itself.
            (field, true),
            (nowhere, false),
        ] {
            assert_eq!(send(id, &escape), outside);
        }
        // Another key says nothing of the Escape before it.
        assert!(send(toolbar, &escape));
        assert!(send(in_pane, &pressed("f", keyboard::Modifiers::empty())));
        // An overlay took this one.
        trace.record(&Event::Keyboard(escape));
        assert!(!trace.escaped_outside_panes());
    }

    #[test]
    fn a_chord_in_a_sidebar_popover_is_placed_in_the_sidebar() {
        use cosmic::iced::advanced::{clipboard, widget::operation::focusable::focus};
        use cosmic::widget::{popover, space, text_input};

        let id = Id::unique();
        let trace = InputTrace::default();
        let mut window = observe(
            sidebar(
                popover(space::horizontal().width(40.0))
                    .popup(sidebar_popover(
                        text_input("", "text").id(id.clone()).on_input(|_| ()),
                    ))
                    .position(popover::Position::Bottom),
            ),
            &trace,
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(400.0, 400.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let press = pressed("f", keyboard::Modifiers::CTRL);
        let event = Event::Keyboard(press.clone());
        let mut send = |focused: bool| {
            // As the runtime does: the overlay first, then the content
            // unless that took it.
            let taken = {
                let mut overlay = window
                    .as_widget_mut()
                    .overlay(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("the popover is open");
                let overlay = overlay.as_overlay_mut();
                let node = overlay.layout(&renderer, viewport.size());
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                let mut target = focus::<()>(if focused { id.clone() } else { Id::unique() });
                overlay.operate(Layout::new(&node), &renderer, &mut target);
                overlay.update(
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut shell,
                );
                shell.is_event_captured()
            };
            assert_eq!(taken, focused, "a field takes every key it is given");
            if taken {
                return trace.keyboard(&press);
            }
            window.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            trace.keyboard(&press)
        };
        assert_eq!(send(true), KeyboardPlace::SidebarField);
        // The next chord is placed anew.
        assert_eq!(send(false), KeyboardPlace::Pane);
    }

    #[test]
    fn presses_are_timed_wherever_they_land() {
        for press in [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
            Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(1),
                position: Point::ORIGIN,
            }),
        ] {
            let trace = InputTrace::default();
            let before = Instant::now();
            assert!(!trace.pressed_since(before));
            trace.record(&press);
            assert!(trace.pressed_since(before), "{press:?}");
            assert!(!trace.pressed_since(Instant::now() + std::time::Duration::from_secs(1)));
        }
    }

    #[test]
    fn uncommitted_input_method_text_is_composing_until_committed() {
        let trace = InputTrace::default();
        let before = Instant::now();
        trace.record(&Event::InputMethod(input_method::Event::Opened));
        assert!(!trace.composing());
        trace.record(&Event::InputMethod(input_method::Event::Preedit(
            "にほ".into(),
            None,
        )));
        assert!(trace.composing());
        assert!(trace.pressed_since(before), "composing is typing");
        trace.record(&Event::InputMethod(input_method::Event::Preedit(
            String::new(),
            None,
        )));
        assert!(!trace.composing());
        trace.record(&Event::InputMethod(input_method::Event::Preedit(
            "に".into(),
            None,
        )));
        trace.record(&Event::InputMethod(input_method::Event::Commit(
            "に".into(),
        )));
        assert!(!trace.composing());
        trace.record(&Event::InputMethod(input_method::Event::Preedit(
            "ほ".into(),
            None,
        )));
        trace.record(&Event::InputMethod(input_method::Event::Closed));
        assert!(!trace.composing());
    }
}
