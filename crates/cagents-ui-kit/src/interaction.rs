//! Shell effects and input layers that retain native accessibility trees.

use std::{
    borrow::Cow,
    cell::{Cell, OnceCell, RefCell},
    sync::Arc,
    time::Duration,
};

use cosmic::cosmic_theme::{Component, Container, palette::Srgba};
use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use cosmic::iced::{
    Animation, Background, Border, Color, Event, Gradient, Length, Point, Radians, Rectangle,
    Shadow, Size, Vector, gradient::Linear, mouse, time::Instant, window,
};
use cosmic::{Element, Renderer, Theme, widget};
use serde::Deserialize;

mod faded_theme;
mod overflow_fade;
use faded_theme::*;
use overflow_fade::*;

mod composer_popover;
pub use composer_popover::composer_popover;
mod pair;
pub use pair::{footed, footed_reserving, with_inspector};
mod hover_card;
pub use hover_card::{HoverCard, OPEN_DELAY as HOVER_CARD_DELAY, place_for_anchor};
pub mod hover_hold;
pub use hover_hold::hover_region;
mod context_menu;
mod keyed_list;
mod raised;
pub(crate) use raised::Raised;
pub(crate) use raised::closed_beneath_front;
pub use raised::dismissing_backdrop;
mod menu_beneath;
pub use menu_beneath::{MenuSubject, context_menu_beneath, context_menu_of, names_menu};
mod more_below;
pub use more_below::{more_below, more_below_until_read};
mod list_navigation;
pub use list_navigation::{
    ListScroll, ScrollYCell, UniformRows, report_scroll_when, reveal_list_selection,
    selection_offset, track_child_y_bounds, track_scroll_y, track_scroll_y_changes,
    track_scroll_y_changes_with_drag_scroll,
};
mod window_places;
pub use window_places::{OwedPlaces, Places, Scrolled, watch_places_input, window_places};
mod list_step;
pub use list_step::{Ends, ListStep};
mod reveal_focus;
pub(crate) use reveal_focus::revealing_focused;
pub use reveal_focus::{
    focus_group, focus_if_free, holds_place, named_focus_group, reveal_focus, reveal_focused,
    reveal_group, reveal_group_in_view,
};
mod row_focus;
pub(crate) use row_focus::{Passing, RowLookup, passing_control};
pub use row_focus::{
    RowKind, RowMark, focus_row, mark_hash, marked_control, retain_row_focus, row_content,
};
mod focus_fallback;
pub use focus_fallback::{
    Watch, focus_fallbacks, region_focus_fallback, region_focus_fallback_beside,
};
mod attended;
pub use attended::{Announcement, attended, said, said_on_change};
mod focus_report;
pub use focus_report::{FocusedControl, focus_reported};
mod reveal_start;
pub use reveal_start::reveal_start;
mod press_beyond;
pub use press_beyond::press_beyond;
mod second_press;
pub use second_press::closes_whole;
#[cfg(any(test, feature = "test-support"))]
pub use second_press::outwait_double_click;
mod keycap;
#[cfg(any(test, feature = "test-support"))]
pub use keycap::printed_here;
pub use keycap::{
    CHORD_GAP, KeyChord, chords_caps, key_caps, key_hints, key_hints_height, key_hints_width,
    spoken_chords,
};
mod rich_tip;
pub use rich_tip::{RichTip, TipBody, TipRow, TipTone, find as find_tips};
mod surface_tip;
pub use surface_tip::{SurfaceTip, TipSide, tip_host, tip_surface};

use crate::design::space;

/// Native menu hints come from the same grammar as shortcut dispatch.
pub fn menu_shortcuts<'a, A: Clone + 'a>(
    bindings: impl IntoIterator<Item = (&'a [String], A)>,
) -> std::collections::HashMap<widget::menu::KeyBind, A> {
    bindings
        .into_iter()
        .filter_map(|(chords, action)| {
            chords
                .iter()
                .find_map(|chord| crate::workspace_widget::menu_keybind(chord))
                .map(|key| (key, action))
        })
        .collect()
}

/// How far a tooltip sits from the control it names, and how wide it may
/// grow before its label wraps.
const TIP_GAP: f32 = space::XS;
const TIP_MAX_WIDTH: f32 = 320.0;

/// Reject accessibility requests whose native event identity disagrees with
/// their declared target, before a control can act on only one of the two.
pub fn a11y_target<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::A11yTarget,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Let a focused field answer Escape before its native blur handler runs. A
/// menu open inside `content` is what Escape closes first.
pub fn focused_escape<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_escape: impl Fn() -> Message + 'a,
) -> Element<'a, Message> {
    focused_key(content, move |event| {
        matches!(
            event,
            cosmic::iced::keyboard::Event::KeyPressed {
                key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
                ..
            }
        )
        .then(&on_escape)
    })
}

/// Route a key from the field that actually owns native focus, before the
/// native input consumes it. Other fields and already captured events keep
/// their own keyboard handling, including after programmatic focus changes.
pub fn focused_key<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::FocusedKey(None),
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// As [`focused_key`], but only while `control` itself has the keyboard: for a
/// row whose own key does something else than those of the controls in it.
pub fn control_key<'a, Message: 'a>(
    control: Id,
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::FocusedKey(Some(control)),
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// Whether a popup, such as a context menu, is open in `content`, which a key
/// such as Escape is for then.
pub(crate) fn any_raised<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &cosmic::Renderer,
) -> bool {
    let mut open = raised::AnyRaised::default();
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut open);
    open.0
}

/// Whether `modifiers` make a key press a chord rather than typing: Ctrl, Alt
/// or Super on Linux, and Ctrl or Cmd on macOS, where Option types characters,
/// such as `@` or `[` on a German keyboard.
pub fn is_chord(modifiers: cosmic::iced::keyboard::Modifiers) -> bool {
    chord_held(modifiers, cfg!(target_os = "macos"))
}

fn chord_held(modifiers: cosmic::iced::keyboard::Modifiers, macos: bool) -> bool {
    modifiers.control() || modifiers.logo() || (modifiers.alt() && !macos)
}

/// The text a key press types, or `None` for a chord ([`is_chord`]), a
/// control key, or a blank: Space presses the focused row.
pub fn typed_text(event: &cosmic::iced::keyboard::Event) -> Option<&str> {
    match event {
        cosmic::iced::keyboard::Event::KeyPressed {
            text: Some(text),
            modifiers,
            ..
        } if !is_chord(*modifiers)
            && !text.chars().any(char::is_control)
            && !text.trim().is_empty() =>
        {
            Some(text)
        }
        _ => None,
    }
}

/// Whether `event` would type into, edit or send what is behind an open menu.
/// The menu takes such a key or does nothing with it, so what the reader
/// types never lands in a field the menu covers. A chord ([`is_chord`]) goes
/// on, as the window's shortcuts do, and so do the keys that move the
/// keyboard, such as Tab.
pub(crate) fn types(event: &cosmic::iced::Event) -> bool {
    use cosmic::iced::{
        Event,
        advanced::input_method,
        keyboard::{self, Key, key::Named},
    };
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            text,
            modifiers,
            ..
        }) => {
            crate::text_selection::deletion_motion_for(*modifiers, key, cfg!(target_os = "macos"))
                .is_some()
                || (!is_chord(*modifiers)
                    && (matches!(
                        key,
                        Key::Named(Named::Enter | Named::Backspace | Named::Delete)
                    ) || text.as_ref().is_some_and(|text| {
                        !text.is_empty() && !text.chars().any(char::is_control)
                    })))
        }
        Event::InputMethod(event) => matches!(
            event,
            input_method::Event::Preedit(..) | input_method::Event::Commit(_)
        ),
        _ => false,
    }
}

/// A picker's result rows, on which typing goes on searching: a letter typed
/// while a row has focus becomes `on_type(letter)`, for the picker to add to
/// its search field's query, as a palette does. Keep the field itself outside
/// `rows`, so it edits its own query where its cursor is.
pub fn type_to_search<'a, Message: 'a>(
    rows: impl Into<Element<'a, Message>>,
    on_type: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    focused_key(rows, move |event| {
        typed_text(event).map(|text| on_type(text.to_owned()))
    })
}

/// Answer a key that nothing inside `content` claimed, wherever focus is. An
/// open context menu claims the Escape that closes it, for example, so only a
/// second Escape reaches the surface around it. Unlike an application-wide key
/// subscription, nothing outside `content` can claim the key first.
pub fn unclaimed_key<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::UnclaimedKey(Focus::Anywhere),
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// As [`unclaimed_key`], but only while a control inside `content` has the
/// keyboard: for a surface that shares the window with others being typed in.
/// A field that only lets go of the keyboard has no use for the key, as one
/// has none for Escape, so the first press reaches `on_key`.
pub fn focused_unclaimed_key<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::UnclaimedKey(Focus::Inside),
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// As [`focused_unclaimed_key`], but only while the keyboard is on a control
/// it can stop on. A press anywhere else, such as on text to select it, takes
/// the keyboard off that control: a key pressed over a selection isn't meant
/// for the controls beside it.
pub fn control_unclaimed_key<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::UnclaimedKey(Focus::Control),
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// `content`, each of whose controls a screen reader describes as `words`: what
/// a key does from there besides pressing it, which a sighted reader finds
/// elsewhere. A field and a text to select in are controls too. One that is
/// off, or whose description names that key, keeps what it says, and any other
/// description comes before `words`.
/// Pass `None` rather than leave it out, which would start `content` afresh.
pub fn describe_controls<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    words: Option<String>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::DescribeControls(words),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Takes a key from whichever of `controls` has the keyboard while some of it
/// is out of view, for `on_key` to show it instead of letting the key press
/// what can't be seen. `content` includes any scrollable the controls are in,
/// which would otherwise hide from it what the pane around them cuts off.
pub fn key_out_of_view<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    controls: Vec<Id>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::KeyOutOfView { controls },
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// Where the keyboard has to be for a key to be answered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Anywhere,
    /// On anything inside, selected text included.
    Inside,
    /// On a control inside that Tab stops on.
    Control,
}

#[derive(Default)]
struct ChildFocus(bool);

/// Whether the control with this ID has the keyboard.
struct ControlFocus<'a>(&'a Id, bool);

impl Operation for ControlFocus<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.1 |= state.is_focused() && id == Some(self.0);
    }
}

/// Where the focused control beneath is, if Tab stops on it.
#[derive(Default)]
struct FocusedStop(Option<Rectangle>);

impl Operation for FocusedStop {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() && is_scope_stop(id, state) {
            self.0 = Some(bounds);
        }
    }
}

/// Finds whether one of `controls` has the keyboard while some of it is out of
/// view: outside `shown`, or scrolled past an edge of a scrollable around it.
struct FocusOutOfView<'a> {
    controls: &'a [Id],
    /// What of the walked content is in view, before it is scrolled.
    shown: Rectangle,
    /// `shown` for the content of the scrollable walked next.
    entering: Option<Rectangle>,
    found: bool,
}

impl Operation for FocusOutOfView<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let around = self.shown;
        if let Some(shown) = self.entering.take() {
            self.shown = shown;
        }
        operate(self);
        self.shown = around;
    }
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        // A scrollable lays its content out where it would be unscrolled.
        let shown = bounds
            .intersection(&self.shown)
            .unwrap_or(Rectangle::new(bounds.position(), Size::ZERO));
        self.entering = Some(shown + translation);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.found |= state.is_focused()
            && id.is_some_and(|id| self.controls.contains(id))
            && !in_view(bounds, &self.shown);
    }
}

fn out_of_view<Message>(
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
    viewport: &Rectangle,
    controls: &[Id],
) -> bool {
    let mut look = FocusOutOfView {
        controls,
        shown: *viewport,
        entering: None,
        found: false,
    };
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut look);
    look.found
}

/// Takes the keyboard off a control the pointer isn't on. Text keeps it, for
/// its selection to be copied.
struct LeaveStops {
    cursor: mouse::Cursor,
    left: bool,
}

impl Operation for LeaveStops {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() && is_scope_stop(id, state) && !self.cursor.is_over(bounds) {
            state.unfocus();
            self.left = true;
        }
    }
}

/// Whether all of `bounds` is in `viewport`, give or take a rounded pixel. What
/// is taller than that can never be: it is in view once it fills it.
fn in_view(bounds: Rectangle, viewport: &Rectangle) -> bool {
    const ROUNDING: f32 = 0.5;
    let (bottom, end) = (bounds.y + bounds.height, viewport.y + viewport.height);
    let whole = bounds.y >= viewport.y - ROUNDING && bottom <= end + ROUNDING;
    let fills = viewport.height > 0.0
        && bounds.height > viewport.height
        && bounds.y <= viewport.y + ROUNDING
        && bottom >= end - ROUNDING;
    bounds.x >= viewport.x - ROUNDING
        && bounds.x + bounds.width <= viewport.x + viewport.width + ROUNDING
        && (whole || fills)
}

impl Operation for ChildFocus {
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

/// What a control says of the menu a key is about to open on it. A control
/// offers one from its `operate`, and answers where it was wanted.
#[derive(Default)]
pub struct MenuPlace {
    pub wanted: bool,
    /// Where the menu opens: at the caret of a text, say.
    pub at: Option<Point>,
}

/// Finds whether a control beneath has keyboard focus, and where it wants a
/// menu opened by a key.
#[derive(Default)]
struct KeyboardMenu {
    focus: ChildFocus,
    at: Option<Point>,
}

impl Operation for KeyboardMenu {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.focus.focusable(id, bounds, state);
    }
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(place) = state.downcast_mut::<MenuPlace>() {
            place.wanted = true;
            self.at = self.at.or(place.at);
        }
    }
}

/// The keys that step through a list ([`ListStep::pressed`]) stay inside the
/// list that owns native keyboard focus.
pub fn keyboard_list<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    enabled: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::KeyboardList(enabled),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

pub fn keyboard_list_row<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::ListRow,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Keyed row state with the standard column's accessibility traversal.
pub fn keyed_list_rows<'a, Message: 'a>(
    rows: Vec<([u8; 32], Element<'a, Message>)>,
) -> Element<'a, Message> {
    keyed_list_rows_with_spacing(rows, 0.0)
}

/// Keyed rows with the requested spacing between children.
pub fn keyed_list_rows_with_spacing<'a, Message: 'a>(
    rows: Vec<([u8; 32], Element<'a, Message>)>,
    spacing: f32,
) -> Element<'a, Message> {
    keyed_list::view(rows, spacing)
}

/// A column `width` wide whose rows keep their state under any key: a page of
/// a long list, whose rows change places as others mount and unmount.
pub fn keyed_column<'a, Key, Message: 'a>(
    rows: Vec<(Key, Element<'a, Message>)>,
    spacing: f32,
    width: impl Into<Length>,
) -> Element<'a, Message>
where
    Key: Copy + Eq + std::hash::Hash + 'static,
{
    keyed_list::vertical_observed(
        rows,
        spacing,
        cosmic::iced::Padding::ZERO,
        width.into(),
        None,
        None,
    )
}

/// Keyed horizontal controls retain native focus when their order changes.
pub fn keyed_control_row<'a, Message: 'a>(
    controls: Vec<([u8; 32], Element<'a, Message>)>,
    spacing: f32,
    on_focus: impl Fn(Option<[u8; 32]>) + 'a,
) -> Element<'a, Message> {
    keyed_list::horizontal_observed(controls, spacing, Some(Box::new(on_focus)))
}

/// A filter field at the head of a keyboard list. Down enters its first
/// result; editing keys (including Home/End) remain the field's own.
pub fn keyboard_list_entry<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::ListEntry,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

pub(crate) struct ListRowMarker {
    pub(crate) entry: bool,
}

#[derive(Default)]
struct ListFocus {
    rows: Vec<Rectangle>,
    focused: Option<usize>,
    active: Option<usize>,
    active_entry: bool,
    focused_entry: bool,
    views: list_step::Views,
    /// How tall the view the focused row scrolls in is.
    view: Option<f32>,
}

impl Operation for ListFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let before = self.views.enter();
        operate(self);
        self.views = before;
    }
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        _translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        self.views.scrollable(bounds);
    }
    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(lookup) = state.downcast_mut::<RowLookup>() {
            lookup.list_step = true;
            return;
        }
        if let Some(marker) = state.downcast_ref::<ListRowMarker>() {
            self.active_entry = marker.entry;
            self.active = Some(self.rows.len());
            self.rows.push(bounds);
        }
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if let Some(index) = self.active.take()
            && state.is_focused()
        {
            self.focused = Some(index);
            self.focused_entry = self.active_entry;
            self.view = self.views.around;
        }
    }
}

/// Whether `event` presses a key that moves focus between controls. A
/// tooltip that follows focus watches for them while it has none, to tell a
/// key's focus from a click's. With Ctrl, Alt or Super held such a key is a
/// shortcut: it can open or switch to a pane, which then gives focus to a
/// control the person didn't move to. A release doesn't count: the shortcut's
/// key can be let go after its modifier.
pub(crate) fn moves_focus(event: &Event) -> bool {
    use cosmic::iced::keyboard::{Event as Keyboard, Key, key::Named};
    let Event::Keyboard(Keyboard::KeyPressed { key, modifiers, .. }) = event else {
        return false;
    };
    !(modifiers.control() || modifiers.alt() || modifiers.logo())
        && matches!(
            key,
            Key::Named(
                Named::Tab
                    | Named::ArrowUp
                    | Named::ArrowDown
                    | Named::ArrowLeft
                    | Named::ArrowRight
                    | Named::Home
                    | Named::End
                    | Named::PageUp
                    | Named::PageDown
            )
        )
}

struct MoveListFocus {
    target: usize,
    index: usize,
    active: Option<usize>,
    /// When the key moved focus to another row, if it did. The list takes
    /// the key, so the tooltips in it are told: they never see it, and the
    /// row it reached would not count the focus as a key's.
    keyed: Option<Instant>,
}

impl Operation for MoveListFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(lookup) = state.downcast_mut::<RowLookup>() {
            lookup.list_step = true;
            return;
        }
        if state.is::<ListRowMarker>() {
            self.active = Some(self.index);
            self.index += 1;
        } else if let Some(at) = self.keyed
            && let Some(tip) = state.downcast_mut::<State>()
        {
            tip.focus.key_at = Some(at);
        }
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if let Some(index) = self.active.take() {
            if index == self.target {
                state.focus();
            } else {
                state.unfocus();
            }
        }
    }
}

/// How long a control takes to answer the pointer.
pub(crate) const HOVER_DURATION: Duration = Duration::from_millis(120);
const TOOLTIP_DELAY: Duration = Duration::from_millis(300);

/// The lowercase Latin letter or symbol a key press names, for matching
/// chords such as Ctrl+S.
///
/// A key whose layout produces a single Latin-script character is read as
/// that character, so a remapped layout (Dvorak, AZERTY) keeps its own
/// letters. Any other script falls back to the physical key, so a chord
/// stays where it is on a Cyrillic, Greek or other non-Latin layout instead
/// of doing nothing.
pub fn latin_key(
    key: &cosmic::iced::keyboard::Key,
    physical_key: cosmic::iced::keyboard::key::Physical,
) -> Option<char> {
    key.to_latin(physical_key)
        .map(|key| key.to_ascii_lowercase())
}

/// Whether a key press asks the language server for completions: Ctrl+Space,
/// on macOS as well, where Spotlight has Cmd+Space.
///
/// The space bar has no `Named` variant in this toolkit, and a press with a
/// modifier usually carries no text, so the physical key is the reliable
/// signal; the character is for backends that do report it.
pub fn completion_chord(
    key: &cosmic::iced::keyboard::Key,
    physical_key: cosmic::iced::keyboard::key::Physical,
    modifiers: cosmic::iced::keyboard::Modifiers,
) -> bool {
    use cosmic::iced::keyboard::{
        Key,
        key::{Code, Physical},
    };
    modifiers.control()
        && !modifiers.alt()
        && !modifiers.logo()
        && (matches!(physical_key, Physical::Code(Code::Space))
            || matches!(key, Key::Character(value) if value == " "))
}

pub fn font_zoom_chord(
    key: &cosmic::iced::keyboard::Key,
    physical: cosmic::iced::keyboard::key::Physical,
    modifiers: cosmic::iced::keyboard::Modifiers,
) -> Option<i8> {
    use cosmic::iced::keyboard::{
        Key,
        key::{Code, Physical},
    };
    if !crate::settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo()) {
        return None;
    }
    match (key.as_ref(), physical) {
        (Key::Character("=" | "+"), _) | (_, Physical::Code(Code::Equal)) => Some(1),
        (Key::Character("-"), _) | (_, Physical::Code(Code::Minus)) if !modifiers.shift() => {
            Some(-1)
        }
        (Key::Character("0"), _) | (_, Physical::Code(Code::Digit0)) if !modifiers.shift() => {
            Some(0)
        }
        _ => None,
    }
}

/// Keep tab cycling and location history shortcuts from indenting text or
/// moving the caret in the editor before navigation.
/// The application's keyboard subscription owns navigation and Control release.
pub fn reserve_tab_history<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    enabled: bool,
    navigation: [Option<crate::settings::ShortcutBinding>; 2],
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::TabHistory(enabled.then_some(navigation)),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Full-bounds hover feedback for a group whose parts take none of their own,
/// such as an editor tab holding its title and its close control: the
/// shell's hover tint over all of it, including while a child captures the
/// event. Never wrap a control whose style already fills on hover; the two
/// tints stack, and a hovered peer outweighs the selected one.
/// The native animation clock requests frames only until its target is reached.
pub fn hover<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Hover,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Keeps passive window-frame subscriptions advancing only while state animates.
pub fn drive_animation<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    active: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::DriveAnimation(active),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Reveal a right-anchored pane without reflowing its contents on every frame.
pub fn reveal_width<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    width: f32,
    progress: f32,
) -> Element<'a, Message> {
    reveal_width_aligned(content, width, progress, false)
}

/// Treat a vertical mouse wheel as horizontal motion.
///
/// iced's native scrollable only swaps axes while Shift is held. Tab strips
/// are horizontal-only, so a normal wheel should move them without a modifier.
pub fn horizontal_wheel<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(WheelInput {
        content: content.into(),
    })
}

/// Fade the leading/trailing edges of a horizontal strip when it can scroll.
///
/// Tab rows hide their scrollbar; the fade is the usual hint that more tabs
/// sit off-screen.
pub fn overflow_fade_x<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Horizontal,
        fill: Box::new(crate::design::base),
        headers: false,
        rail: 0.0,
        radius: cosmic::iced::border::Radius::from(0.0),
    })
}

/// As [`overflow_fade_x`], over a surface whose colour is `fill` rather
/// than the window's.
pub fn overflow_fade_x_over<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Horizontal,
        fill: Box::new(fill),
        headers: false,
        rail: 0.0,
        radius: cosmic::iced::border::Radius::from(0.0),
    })
}

/// As [`overflow_fade_x_over`], leaving `rail` pixels at the bottom unfaded so
/// a visible horizontal scrollbar rail and thumb keep full strength.
pub fn overflow_fade_x_with_rail<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
    rail: f32,
) -> Element<'a, Message> {
    overflow_fade_x_with_rail_rounded(content, fill, rail, cosmic::iced::border::Radius::from(0.0))
}

/// As [`overflow_fade_x_with_rail`], shaping the fade's outer corners to
/// `radius` so horizontal fades inside a vertically clipped rounded frame stay
/// inside its inner corner arcs.
pub fn overflow_fade_x_with_rail_rounded<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
    rail: f32,
    radius: cosmic::iced::border::Radius,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Horizontal,
        fill: Box::new(fill),
        headers: false,
        rail,
        radius,
    })
}

/// Fade the top and bottom edges of a vertical scrollable while content
/// continues past them.
///
/// A scroll viewport clips its content wherever its bounds happen to end.
/// Where that edge meets a rule or the pane's own edge, the cut reads as
/// content passing out of view; where it ends in open space, such as the gap
/// above a composer or below a heading, it slices a line of text in half
/// at a boundary nothing on screen explains. The fade turns that slice into
/// content receding at the edge, and grows from nothing over the last stretch
/// of travel, so it never pops in or out at either end.
///
/// `content` must be the scrollable itself, or wrap it without other
/// scrollables in between: the outermost scrollable inside decides the fade.
/// `fill` is the surface the scrollable is drawn on, which the fade dissolves
/// into; the scrollbar's rail at the trailing edge is left unfaded.
pub fn overflow_fade_y<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
) -> Element<'a, Message> {
    overflow_fade_y_rounded(content, fill, cosmic::iced::border::Radius::from(0.0))
}

/// As [`overflow_fade_y`], for content that ends `trailing` short of the
/// scrollable, farther than its rail: the fade ends with the content, and so
/// clear of a rounded corner of the surface beside it.
pub fn overflow_fade_y_short<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
    trailing: f32,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Vertical,
        fill: Box::new(fill),
        headers: false,
        rail: trailing.max(crate::design::SCROLLBAR_GUTTER),
        radius: cosmic::iced::border::Radius::from(0.0),
    })
}

/// As [`overflow_fade_y`], shaping the fade's outer corners to `radius` so
/// fades inside a rounded bordered frame stay inside its inner corner arc.
pub fn overflow_fade_y_rounded<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
    radius: cosmic::iced::border::Radius,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Vertical,
        fill: Box::new(fill),
        headers: false,
        rail: crate::design::SCROLLBAR_GUTTER,
        radius,
    })
}

/// As [`overflow_fade_y`], for a list whose own headers pin to its top
/// edge: while one is pinned there, the header holds that edge, fading what
/// passes under it, and a fade at the edge would cover the header itself.
///
/// The top fade is never deeper than the distance from the edge to the
/// nearest of the list's groups, so it recedes as a header comes up to the
/// edge and grows back as a group's end leaves it, rather than switching at
/// full depth. The list marks itself and each of its groups with
/// [`PinnedHeaders`] when operated on.
pub fn overflow_fade_y_under_headers<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    fill: impl Fn(&Theme) -> cosmic::iced::Color + 'a,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Vertical,
        fill: Box::new(fill),
        headers: true,
        rail: crate::design::SCROLLBAR_GUTTER,
        radius: cosmic::iced::border::Radius::from(0.0),
    })
}

/// Marks, through [`Operation::custom`], a list whose groups' headers pin to
/// the top edge of the scrollable around it, and then each of those groups
/// with its whole extent. See [`overflow_fade_y_under_headers`].
pub(crate) enum PinnedHeaders {
    List,
    Group,
}

/// How deep below its scrollable a [`PinnedHeaders::List`] is looked for,
/// and below the list each [`PinnedHeaders::Group`]. Both sit near the top of
/// what wraps them; looking no deeper keeps the rows beside them from being
/// walked on every event, and counting each from its own start keeps a
/// wrapper around the list from hiding its groups.
const PINNED_LIST_DEPTH: usize = 8;
const PINNED_GROUP_DEPTH: usize = 4;

#[cfg(test)]
thread_local! {
    static TOP_FADES: RefCell<Option<Vec<f32>>> = const { RefCell::new(None) };
}

/// The depth of every top fade drawn under pinned headers while `draw` runs.
#[cfg(test)]
pub(crate) fn capture_top_fades(draw: impl FnOnce()) -> Vec<f32> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TOP_FADES.with(|fades| fades.replace(None));
        }
    }
    TOP_FADES.with(|fades| assert!(fades.replace(Some(Vec::new())).is_none()));
    let _reset = Reset;
    draw();
    TOP_FADES.with(|fades| fades.take().unwrap())
}

/// Fades what passes under a pinned header, `area` being the stretch just
/// below it, into `color`: transparent at the area's bottom, `color` where it
/// meets the header.
pub(crate) fn fade_below_header(renderer: &mut Renderer, area: Rectangle, color: Color) {
    fill_overflow_fade(renderer, area, Edge::Top, color);
}

/// Fades what lies under `area` into `color` towards its end: clear at its
/// start, `color` at its end, where an opaque fill of `color` goes on.
pub(crate) fn fade_into_end(renderer: &mut Renderer, area: Rectangle, color: Color) {
    fill_overflow_fade(renderer, area, Edge::Right, color);
}

/// Fades what reaches the top and the bottom of `area` into `color`: opaque
/// at each edge and clear `top` and `bottom` inside it. A depth of zero
/// draws nothing at that edge. Draw it within a layer clipped to `area`.
pub(crate) fn fade_vertical_edges(
    renderer: &mut Renderer,
    area: Rectangle,
    top: f32,
    bottom: f32,
    color: Color,
) {
    if top > 0.0 {
        fill_overflow_fade(
            renderer,
            Rectangle {
                height: top,
                ..area
            },
            Edge::Top,
            color,
        );
    }
    if bottom > 0.0 {
        fill_overflow_fade(
            renderer,
            Rectangle {
                y: area.y + area.height - bottom,
                height: bottom,
                ..area
            },
            Edge::Bottom,
            color,
        );
    }
}

/// Lets a single line run past its width and fades its trailing edge into
/// `background`, rather than cutting it off or ending it in an ellipsis.
///
/// The content is laid out at its natural width and clipped to the width it
/// is given; the fade is drawn only when something is cut. `background` is
/// the opaque colour behind the line, which the fade blends into.
pub fn fade_overflow<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    background: impl Fn(&Theme) -> Color + 'a,
) -> Element<'a, Message> {
    Element::new(FadeOverflow {
        content: content.into(),
        background: Box::new(background),
    })
}

/// Shows `content` without letting anyone use it: a glimpse of a pane drawn
/// elsewhere, whose buttons and links belong to the pane itself.
///
/// Only redraw requests reach the content, so its spinners and streaming text
/// keep moving. Pointer and keyboard input, focus and other widget operations
/// stop here, so nothing inside takes a click, claims an ID the real pane
/// uses, or is reached by assistive technology as a second copy of the pane.
pub fn inert<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Inert {
        content: content.into(),
        clip_redraw: false,
    })
}

/// An inert viewport whose bounds also clip visibility observed on redraw.
pub fn clipped_inert<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Inert {
        content: content.into(),
        clip_redraw: true,
    })
}

/// Projects a wheel gesture onto the horizontal axis, taking the axis it
/// mostly moves along.
///
/// Summing the two components cancels a diagonal trackpad gesture exactly - a
/// gesture reporting `x = -d, y = +d` sums to zero - and [`WheelInput`]
/// has already replaced the original event by then, so the motion is discarded
/// rather than forwarded. Only one axis is taken, by magnitude rather than by
/// `x == 0`: a trackpad reports a small nonzero `x` on a two-finger drag that
/// is plainly vertical, and testing for exact zero would hand the gesture to
/// that jitter. A tie goes to the horizontal axis.
fn wheel_as_horizontal(delta: mouse::ScrollDelta) -> Event {
    fn horizontal(x: f32, y: f32) -> f32 {
        if y.abs() > x.abs() { y } else { x }
    }
    let x = match delta {
        mouse::ScrollDelta::Lines { x, y } => horizontal(x, y) * 60.0,
        mouse::ScrollDelta::Pixels { x, y } => horizontal(x, y),
    };
    Event::Mouse(mouse::Event::WheelScrolled {
        delta: mouse::ScrollDelta::Pixels { x, y: 0.0 },
    })
}

/// Reveal a left-anchored pane without reflowing its contents on every frame.
pub fn reveal_leading_width<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    width: f32,
    progress: f32,
) -> Element<'a, Message> {
    reveal_width_aligned(content, width, progress, true)
}

fn reveal_width_aligned<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    width: f32,
    progress: f32,
    leading: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::RevealWidth {
            width: width.max(0.0),
            progress: progress.clamp(0.0, 1.0),
            leading,
        },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Fades semantic COSMIC surfaces and text without moving them.
///
/// This is not a renderer opacity group: the pinned renderer has no group-alpha
/// operation, and its SVG recoloring ignores color alpha, even for symbolic
/// icons. Icons/images must use their own `.opacity(progress)`; explicit custom
/// colors and styles which replace alpha must also apply `progress` themselves.
/// Child events, focus, overlays, and accessibility remain available throughout.
pub fn fade<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    progress: f32,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Fade(progress.clamp(0.0, 1.0)),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Delayed, stationary tooltips that do not hide their control from assistive
/// technology (the pinned upstream Tooltip does not forward a11y nodes).
/// Give the control its own accessible name. What the tip says beyond that name
/// becomes the control's description, unless the control describes itself. The
/// dwell clock follows the control, not its label, so live status text cannot
/// postpone it.
pub fn tooltip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
) -> Element<'a, Message> {
    tooltip_positioned(content, label, TipPlacement::Below)
}

/// Keep a tooltip above chrome whose native child surface covers the area below.
pub fn tooltip_above<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
) -> Element<'a, Message> {
    tooltip_positioned(content, label, TipPlacement::Above)
}

/// A tooltip that a screen reader hears as `description` rather than as what
/// it shows, for a control whose name already says most of the tip in other
/// words. The description holds only what the name leaves out, and is empty
/// when that is nothing.
pub fn tooltip_described<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    description: impl Into<Cow<'a, str>>,
) -> Element<'a, Message> {
    tooltip_with(
        content,
        label,
        TipPlacement::Below,
        Some(description.into()),
    )
}

/// [`tooltip_beside`], described as [`tooltip_described`] is, whose tip is
/// worded as it opens: one that says how long ago something was then needs no
/// redraw as time passes. Worded as nothing, it doesn't show.
pub fn tooltip_beside_worded_on_open<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Fn() -> TipBody<'static> + 'a,
    description: impl Into<Cow<'a, str>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: Some(Tip {
            source: TipSource::Dynamic {
                generation: Box::new(|| 0),
                build: Box::new(label),
                built: None,
            },
            placement: TipPlacement::Beside { rest: 0.0 },
            explains_disabled: false,
            spoken: Some(description.into()),
            content: None,
        }),
        on_focused_key: None,
    }
    .into()
}

/// [`tooltip_described`], placed as [`tooltip_above`] is.
pub(crate) fn tooltip_above_described<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    description: impl Into<Cow<'a, str>>,
) -> Element<'a, Message> {
    tooltip_with(
        content,
        label,
        TipPlacement::Above,
        Some(description.into()),
    )
}

/// [`tooltip_above`] for the control of a menu that opens above it too, such
/// as a composer footer's picker. While the menu is `open` there is no tip,
/// which would be drawn over the menu's choices.
pub fn menu_tooltip_above<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    open: bool,
) -> Element<'a, Message> {
    if open {
        tipless_tooltip(content)
    } else {
        tooltip_above(content, label)
    }
}

/// Like [`tooltip_above`], but builds its body on demand while open and
/// refreshes it only when `generation` advances. Used by live status
/// indicators that redraw without rebuilding the window's view.
pub fn tooltip_above_live<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    generation: impl Fn() -> u64 + 'a,
    label: impl Fn() -> TipBody<'static> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: Some(Tip {
            source: TipSource::Dynamic {
                generation: Box::new(generation),
                build: Box::new(label),
                built: None,
            },
            placement: TipPlacement::Above,
            explains_disabled: false,
            spoken: None,
            content: None,
        }),
        on_focused_key: None,
    }
    .into()
}

/// A tooltip for a control as tall as its pane, such as the model picker's
/// provider rail, where one above or below would open far from the pointer. It opens
/// at the control's leading side, level with where the pointer rested, or
/// beside its middle when no pointer opened it.
pub fn tooltip_beside<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
) -> Element<'a, Message> {
    tooltip_beside_row(content, label, 0.0)
}

/// [`tooltip_beside`] for a control that other controls follow in its row,
/// taking up `rest` of it. The tip opens past them, where it would otherwise
/// cover what the pointer may be on its way to.
pub(crate) fn tooltip_beside_row<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    rest: f32,
) -> Element<'a, Message> {
    tooltip_positioned(content, label, TipPlacement::Beside { rest })
}

/// A tooltip that says why its disabled control can't be used, such as
/// "Turn off regular expressions (.*) to preserve case".
///
/// [`tooltip`] names a control and hides on a disabled one, whose name is no
/// longer an offer. This one shows on a disabled control, so wrap a control
/// with it only while the control is disabled, and with [`tooltip`]
/// otherwise. The reason is the control's description too, as a tooltip's is.
pub fn disabled_tooltip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    reason: impl Into<TipBody<'a>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: Some(Tip {
            source: TipSource::Static(reason.into()),
            placement: TipPlacement::Below,
            explains_disabled: true,
            spoken: None,
            content: None,
        }),
        on_focused_key: None,
    }
    .into()
}

/// Why a control can't be pressed, kept only while it can't: the
/// [`disabled_tooltip`] it shows then instead of hiding its tip, and its
/// accessible description. The kit's icon and text buttons both take one, so
/// a reason reads and announces the same on either.
pub(crate) struct DisabledReason<'a>(Option<Cow<'a, str>>);

impl<'a> DisabledReason<'a> {
    /// `reason` while the control has no press message; nothing once it can
    /// be pressed, when the reason no longer holds.
    pub(crate) fn new(reason: Option<Cow<'a, str>>, enabled: bool) -> Self {
        Self(reason.filter(|_| !enabled))
    }

    /// The description it gives a control named `name`: none where it would
    /// only say the name again, as a busy "Opening agent…" control's would.
    pub(crate) fn description(&self, name: &str) -> Option<Cow<'a, str>> {
        self.0.clone().filter(|reason| reason != name)
    }

    /// `control` in the tooltip that says the reason, while there is one;
    /// otherwise `control` as `otherwise` wraps it.
    pub(crate) fn wrap<Message: 'a>(
        self,
        control: Element<'a, Message>,
        otherwise: impl FnOnce(Element<'a, Message>) -> Element<'a, Message>,
    ) -> Element<'a, Message> {
        match self.0 {
            Some(reason) => disabled_tooltip(control, reason),
            None => otherwise(control),
        }
    }
}

/// `content` in the tooltip wrapper a [`tooltip`] or [`disabled_tooltip`] puts
/// it in, with no tip. A control that carries a tooltip only in some states
/// takes this otherwise, so its widget tree keeps one shape and hover/keyboard
/// focus stays on it across transitions.
pub fn tipless_tooltip<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Where a tooltip opens around its control.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TipPlacement {
    /// Beneath it, or above it where there is no room beneath.
    Below,
    Above,
    /// At its leading side, level with the pointer, or where there is no room
    /// there, past the `rest` of its row.
    Beside {
        rest: f32,
    },
}

fn tooltip_positioned<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    placement: TipPlacement,
) -> Element<'a, Message> {
    tooltip_with(content, label, placement, None)
}

fn tooltip_with<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    placement: TipPlacement,
    spoken: Option<Cow<'a, str>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: Some(Tip {
            source: TipSource::Static(label.into()),
            placement,
            explains_disabled: false,
            spoken,
            content: None,
        }),
        on_focused_key: None,
    }
    .into()
}

/// Keep the native menu beside its content: the pinned COSMIC ContextMenu
/// does not forward `mouse_interaction`, so wrapping the content inside it
/// loses every child cursor. The transparent front layer owns menu gestures;
/// the real content retains its native input, cursor and accessibility tree.
/// Schedule a frame when a stationary right click opens the menu.
pub fn context_menu<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    menu: Vec<widget::menu::Tree<Message>>,
) -> Element<'a, Message> {
    Effect {
        content: layer(content.into(), context_menu::surface(menu)),
        kind: Kind::ContextMenu,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// [`context_menu`] whose entries are built only when the menu opens, for
/// rows whose menu would otherwise be assembled on every view.
pub fn context_menu_lazy<'a, Message: Clone + 'static>(
    content: impl Into<Element<'a, Message>>,
    builder: impl Fn() -> Vec<widget::menu::Tree<Message>> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: layer(content.into(), context_menu::lazy_surface(builder)),
        kind: Kind::ContextMenu,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Whether a press of `key` asks for the menu of what has the keyboard: the
/// Menu key, or Shift+F10.
pub fn is_menu_key(
    key: &cosmic::iced::keyboard::Key,
    modifiers: cosmic::iced::keyboard::Modifiers,
) -> bool {
    use cosmic::iced::keyboard::{Key, key::Named};
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return false;
    }
    match key {
        Key::Named(Named::ContextMenu) => true,
        Key::Named(Named::F10) => modifiers.shift(),
        _ => false,
    }
}

thread_local! {
    /// Whether the last press a [`notes_input`] surface saw was the
    /// pointer's or a finger's rather than a key's.
    static POINTER_PRESSED_LAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// See [`pointer_presses`].
    static POINTER_PRESSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Whether the pointer pressed or moved since the last key: see
    /// [`pointer_used_last`].
    static POINTER_USED_LAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether Tab came last, with no pointer motion since: see [`focus_stepped_last`].
    static FOCUS_STEPPED_LAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HELD_MODIFIERS: std::cell::Cell<cosmic::iced::keyboard::Modifiers> =
        const { std::cell::Cell::new(cosmic::iced::keyboard::Modifiers::empty()) };
    /// Whether the reader is on a control they didn't go to: see
    /// [`keyboard_handed_on`].
    static KEYBOARD_HANDED_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where the next Tab or Shift+Tab goes, once something has decided it.
    static TAB_START: RefCell<Option<NextTab>> = const { RefCell::new(None) };
    /// The popover the last key was pressed in: see [`key_popover`].
    static KEY_POPOVER: RefCell<Option<Id>> = const { RefCell::new(None) };
    /// The control the last press was a key's on: see [`key_pressed_control`].
    static KEY_PRESSED_CONTROL: RefCell<Option<Id>> = const { RefCell::new(None) };
    /// Whether the Space held down pressed a control, whose repeats then
    /// type nothing where the press took the keyboard.
    static SPACE_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The last press, if it was of such a key, and when: see
    /// [`answer_key_pressed_last`].
    static ANSWER_KEY_LAST: std::cell::Cell<Option<(AnswerKey, Instant)>> =
        const { std::cell::Cell::new(None) };
    /// Whether the last key pressed has closed or answered something: see
    /// [`spend_answer_key`].
    static ANSWER_KEY_SPENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the last key pressed is one that rests: see
    /// [`answer_key_pressed_again`].
    static ANSWER_KEY_AGAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What does nothing for now: see [`rest_answer_key`].
    static ANSWER_KEY_RESTS: std::cell::Cell<Option<AnswerKeyRest>> =
        const { std::cell::Cell::new(None) };
    /// [`SECOND_PRESS`], which a test may lengthen.
    static MENU_SECOND_PRESS: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(SECOND_PRESS) };
    /// The keys held down whose presses a menu took: see [`follows_menu_key`].
    static MENU_KEYS: RefCell<Vec<cosmic::iced::keyboard::key::Physical>> =
        const { RefCell::new(Vec::new()) };
    /// A menu closed on an Escape the application is still to see.
    static MENU_ESCAPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How long after a key did something a second press of it is taken for the
/// same one.
pub const SECOND_PRESS: Duration = Duration::from_millis(500);

/// Which presses do nothing, and until when.
#[derive(Clone, Copy)]
struct AnswerKeyRest {
    /// The key pressed again, or else Enter and Escape both.
    key: Option<AnswerKey>,
    until: Instant,
}

impl AnswerKeyRest {
    /// Whether a press of `key`, held down if `repeat`, does nothing. A Space
    /// does nothing only where one was pressed before it: else it is typing.
    fn rests(&self, key: AnswerKey, repeat: bool) -> bool {
        self.key
            .map_or(key != AnswerKey::Space, |resting| resting == key)
            && (repeat || Instant::now() < self.until)
    }
}

/// A key that answers or closes what has the keyboard. Pressed twice, it
/// reaches whatever has the keyboard next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerKey {
    Enter,
    Escape,
    Space,
}

impl AnswerKey {
    fn pressed(event: &cosmic::iced::keyboard::Event) -> Option<Self> {
        use cosmic::iced::keyboard::{Event, Key, key::Named};
        let Event::KeyPressed { key, .. } = event else {
            return None;
        };
        match key {
            Key::Named(Named::Enter) => Some(Self::Enter),
            Key::Named(Named::Escape) => Some(Self::Escape),
            Key::Character(character) if character.as_str() == " " => Some(Self::Space),
            _ => None,
        }
    }
}

/// Notes a press for [`answer_key_pressed_last`], and ends a rest that it
/// isn't part of. A dialog notes the keys pressed in it, which the window
/// beneath may never see.
fn note_answer_key(event: &Event) {
    use cosmic::iced::keyboard;
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(_))
        | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
        | Event::A11y(..) => {
            ANSWER_KEY_LAST.set(None);
            ANSWER_KEY_SPENT.set(false);
            ANSWER_KEY_AGAIN.set(false);
            ANSWER_KEY_RESTS.set(None);
        }
        Event::Keyboard(key @ keyboard::Event::KeyPressed { .. }) if !is_modifier_press(event) => {
            let repeat = matches!(key, keyboard::Event::KeyPressed { repeat: true, .. });
            let pressed = AnswerKey::pressed(key);
            ANSWER_KEY_LAST.set(pressed.map(|key| (key, Instant::now())));
            if !repeat {
                ANSWER_KEY_SPENT.set(false);
            }
            let again = pressed
                .zip(ANSWER_KEY_RESTS.get())
                .is_some_and(|(key, rest)| rest.rests(key, repeat));
            ANSWER_KEY_AGAIN.set(again);
            if !again {
                ANSWER_KEY_RESTS.set(None);
            }
        }
        _ => {}
    }
}

/// The last press, if it was of Enter, Escape or Space, which answer or close
/// what has the keyboard, rather than of the pointer or of another key, such
/// as one that steps between panes. While a press is being answered, it is
/// that one.
pub fn answer_key_pressed_last() -> Option<AnswerKey> {
    ANSWER_KEY_LAST.get().map(|(key, _)| key)
}

/// [`answer_key_pressed_last`], unless that press, or the last repeat of a key
/// held down, is `age` old. What happens then may not be its doing: a dialog
/// can close by itself long after.
pub fn answer_key_pressed_within(age: Duration) -> Option<AnswerKey> {
    ANSWER_KEY_LAST
        .get()
        .filter(|(_, at)| at.elapsed() < age)
        .map(|(key, _)| key)
}

/// Notes that the key pressed last has closed or answered something. Held down,
/// it is to do nothing more: see [`answer_key_spent`].
pub fn spend_answer_key() {
    ANSWER_KEY_SPENT.set(ANSWER_KEY_LAST.get().is_some());
}

/// Whether the key being pressed is held down since it closed or answered
/// something. Any other press ends that, and so does a new one of that key.
pub fn answer_key_spent() -> bool {
    ANSWER_KEY_SPENT.get()
}

/// Whether the key being pressed is one that [`rest_answer_key`] has do
/// nothing: the one that closed something, pressed again. Unlike
/// [`answer_key_rests`], it speaks of a Space too, for what Space presses.
pub fn answer_key_pressed_again() -> bool {
    ANSWER_KEY_AGAIN.get()
}

/// Makes the last press `age` older, as time does or a window that hangs.
#[cfg(any(test, feature = "test-support"))]
pub fn age_answer_key_for_test(age: Duration) {
    ANSWER_KEY_LAST.set(ANSWER_KEY_LAST.get().map(|(key, at)| {
        (
            key,
            at.checked_sub(age).expect("a clock that ran for longer"),
        )
    }));
}

/// Has the Enter or Escape just pressed do nothing if it comes again within
/// `second_press`, or for as long as it is held, where [`answer_key_rests`] is
/// asked. Where no key was pressed for that long, something closed by itself,
/// and either of them may have been on its way there: both do nothing. Any
/// other press ends that, so what is typed there loses nothing. A Space is
/// typing. After the pointer the next key is one of its own.
pub fn rest_answer_key(second_press: Duration) {
    if ANSWER_KEY_LAST.get().is_none() && pointer_pressed_last() {
        ANSWER_KEY_RESTS.set(None);
        return;
    }
    ANSWER_KEY_RESTS.set(Some(AnswerKeyRest {
        key: answer_key_pressed_within(second_press),
        until: Instant::now() + second_press,
    }));
}

/// Whether `event` is a press that [`rest_answer_key`] has do nothing.
pub fn answer_key_rests(event: &cosmic::iced::keyboard::Event) -> bool {
    use cosmic::iced::keyboard::Event;
    let Some(key) = AnswerKey::pressed(event).filter(|key| *key != AnswerKey::Space) else {
        return false;
    };
    let repeat = matches!(event, Event::KeyPressed { repeat: true, .. });
    ANSWER_KEY_RESTS
        .get()
        .is_some_and(|rest| rest.rests(key, repeat))
}

/// Has a second press count as one for `second_press`, on a test's thread.
#[cfg(any(test, feature = "test-support"))]
pub fn set_second_press_for_test(second_press: Duration) {
    MENU_SECOND_PRESS.set(second_press);
}

/// Forgets which press came last and what it has rest, as for someone new at
/// the keyboard. A test that opens one chat after another needs it: a key
/// pressed in the last one would count as the key that opened the next.
#[cfg(any(test, feature = "test-support"))]
pub fn forget_presses_for_test() {
    POINTER_PRESSED_LAST.set(false);
    ANSWER_KEY_LAST.set(None);
    ANSWER_KEY_SPENT.set(false);
    ANSWER_KEY_AGAIN.set(false);
    ANSWER_KEY_RESTS.set(None);
}

/// Whether a Space pressed a control since [`take_space_press`] last asked.
/// The application's key filter, which asks, runs off the UI thread.
static SPACE_PRESSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the Space just captured pressed a control, as Enter does, rather
/// than being typed. Answers once for each press.
pub fn take_space_press() -> bool {
    SPACE_PRESSED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Whether the Space held down now pressed a control: what it does until it
/// is let go is that press's, and never typing.
pub fn space_press_held() -> bool {
    SPACE_HELD.get()
}

fn note_space_press() {
    SPACE_HELD.set(true);
    SPACE_PRESSED.store(true, std::sync::atomic::Ordering::Release);
}

/// Whether `event` repeats a Space that pressed a control. Its press may have
/// moved the keyboard into a field, which would take the repeats as typing.
fn repeats_space_press(event: &Event) -> bool {
    use cosmic::iced::keyboard;
    if let Event::Keyboard(
        keyboard::Event::KeyPressed {
            key, repeat: false, ..
        }
        | keyboard::Event::KeyReleased { key, .. },
    ) = event
        && *key == keyboard::Key::Character(" ".into())
    {
        SPACE_HELD.set(false);
    }
    SPACE_HELD.get()
        && matches!(
            event,
            Event::Keyboard(keyboard::Event::KeyPressed { key, repeat: true, .. })
                if *key == keyboard::Key::Character(" ".into())
        )
}

/// What decides where the next Tab goes.
enum NextTab {
    /// It goes on from this control, while nothing holds keyboard focus: see
    /// [`continue_tab_from`].
    From(Id),
    /// It goes to this control: see [`lead_tab_to`].
    To(Id),
}

/// Notes that an open menu took `event`, when it is a key's press. A repeat is
/// no press of its own: a key held since before the menu opened is let go of
/// where its press went.
pub(crate) fn note_menu_key(event: &Event) {
    use cosmic::iced::keyboard;
    if let Event::Keyboard(keyboard::Event::KeyPressed {
        physical_key,
        repeat: false,
        ..
    }) = event
    {
        MENU_KEYS.with_borrow_mut(|keys| {
            if !keys.contains(physical_key) {
                keys.push(*physical_key);
            }
        });
    }
}

/// [`note_menu_key`] for a menu that a key closes or chooses in. The window
/// never sees that press, and what is behind the menu is to take it for the
/// same one if it comes twice. The menu itself goes on taking it.
pub(crate) fn rest_menu_key(event: &Event) {
    use cosmic::iced::keyboard;
    note_menu_key(event);
    if let Event::Keyboard(key @ keyboard::Event::KeyPressed { repeat: false, .. }) = event {
        note_answer_key(event);
        // What it chooses counts, though the same key opened a submenu first.
        ANSWER_KEY_AGAIN.set(false);
        if AnswerKey::pressed(key).is_some() {
            rest_answer_key(MENU_SECOND_PRESS.get());
        }
    }
}

/// Notes that Escape closed a menu that tells the application nothing of it.
/// The application sees the press all the same, and asks
/// [`take_menu_escape`] before it closes what the menu was open over.
pub(crate) fn note_menu_escape() {
    MENU_ESCAPED.set(true);
}

/// Whether the Escape that has just reached the application closed a menu,
/// said once.
pub fn take_menu_escape() -> bool {
    MENU_ESCAPED.take()
}

/// Whether `event` is what is left of a press a menu took: a repeat, or the
/// key let go of. The press may have closed the menu, and what is behind it
/// has no use for the rest.
pub(crate) fn follows_menu_key(event: &Event) -> bool {
    use cosmic::iced::keyboard;
    MENU_KEYS.with_borrow_mut(|keys| match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            physical_key,
            repeat: true,
            ..
        }) => keys.contains(physical_key),
        Event::Keyboard(
            keyboard::Event::KeyPressed { physical_key, .. }
            | keyboard::Event::KeyReleased { physical_key, .. },
        ) => {
            let before = keys.len();
            keys.retain(|key| key != physical_key);
            keys.len() != before
                && matches!(event, Event::Keyboard(keyboard::Event::KeyReleased { .. }))
        }
        // Another window may have its release.
        Event::Window(window::Event::Unfocused) => {
            keys.clear();
            false
        }
        _ => false,
    })
}

/// `content`, noting whether the reader's last press there was a key or the
/// pointer, for [`pointer_pressed_last`], wherever in it the press lands.
/// The application notes every press in its window, and a popover's
/// surface, which may be drawn apart from it, the press that closes it, so
/// that only a reader on the keyboard is handed back to its opener. A dialog's
/// surface does too. In each, Space presses the focused control: see
/// [`window_input`].
pub fn notes_input<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::NotesInput { popover: None },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// [`notes_input`] for the surface of the popover that `opener` opens, noting
/// too that a key was pressed in it, for [`key_popover`].
pub(crate) fn notes_popover_input<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    opener: Id,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::NotesInput {
            popover: Some(opener),
        },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Notes input for the whole window. If the window owns Tab traversal and
/// nothing holds focus, an unclaimed Tab can continue from a closed
/// popover's opener.
///
/// Here, and in a [`notes_input`] surface, a Space that nothing took presses the
/// focused control, as it does everywhere else on the desktop: buttons
/// themselves answer only Enter. It reaches them as that Enter, so whatever
/// holds an Enter back, as an approval request does until all of it has been
/// in view, holds back a Space too.
pub fn window_input<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    keyboard_nav: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::WindowInput { keyboard_nav },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// [`window_input`], publishing `on_step` for a Tab that continued from a
/// closed popover's opener. The runtime hears of the Tabs it moves focus for
/// itself, but never of this one.
pub fn window_input_reporting_steps<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    keyboard_nav: bool,
    on_step: Message,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::WindowInput { keyboard_nav },
        tip: None,
        on_focused_key: Some(Box::new(move |_| Some(on_step.clone()))),
    }
    .into()
}

/// `content`, the whole window, with every key offered to `on_key` first,
/// whatever control has the keyboard. A key it answers goes no further: a
/// terminal or an editor never sees it. What is typed at a surface that is
/// opening goes through here until the surface has the keyboard, so none of it
/// reaches the control the surface opened over.
pub fn window_key<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_key: impl Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::WindowKey,
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// Where `event` presses, by mouse or touch, for an overlay told `cursor`:
/// `None` when it is no press, or one on something raised over the overlay.
pub(crate) fn press_position(event: &Event, cursor: mouse::Cursor) -> Option<Point> {
    let at = cursor.position()?;
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(_)) => Some(at),
        // A finger's place is its own, whatever the pointer's.
        Event::Touch(cosmic::iced::touch::Event::FingerPressed { position, .. }) => Some(*position),
        _ => None,
    }
}

/// Whether the last press a [`notes_input`] surface saw was the pointer's
/// or a finger's, rather than a key's.
pub fn pointer_pressed_last() -> bool {
    POINTER_PRESSED_LAST.get()
}

/// Whether the control the reader had the keyboard on went away and a list
/// gave the keyboard to one of its rows, and they have only pressed Enter,
/// Space or Escape since. A press there may be one more of the control that
/// went, so what it asks shouldn't be agreed to by the next. That stays so
/// however often it asks, until they move on by key or take the pointer.
pub fn keyboard_handed_on() -> bool {
    KEYBOARD_HANDED_ON.get()
}

/// Has [`keyboard_handed_on`] answer that it was.
#[cfg(any(test, feature = "test-support"))]
pub fn note_keyboard_handed_on() {
    KEYBOARD_HANDED_ON.set(true);
}

/// Has [`keyboard_handed_on`] answer that it wasn't, as after a key that
/// moves the reader on.
#[cfg(any(test, feature = "test-support"))]
pub fn note_reader_moved_on() {
    KEYBOARD_HANDED_ON.set(false);
}

/// A count that every press of the pointer's or a finger's moves on, so that
/// one kept from earlier tells whether there has been a press since.
pub fn pointer_presses() -> u64 {
    POINTER_PRESSES.get()
}

/// Whether the pointer has pressed or moved since the last key a
/// [`notes_input`] surface saw, so that focus arriving now is the pointer's
/// doing: a press, or its motion into a pane that focus follows it to.
pub fn pointer_used_last() -> bool {
    POINTER_USED_LAST.get()
}

/// Notes a press of the pointer's or a finger's, wherever it lands: one
/// outside still means the reader has the pointer in hand.
fn note_pointer_press() {
    POINTER_PRESSED_LAST.set(true);
    POINTER_PRESSES.set(POINTER_PRESSES.get().wrapping_add(1));
    POINTER_USED_LAST.set(true);
    KEYBOARD_HANDED_ON.set(false);
    KEY_PRESSED_CONTROL.set(None);
    FOCUS_STEPPED_LAST.set(false);
    TAB_START.set(None);
}

/// The modifiers held as a [`notes_input`] surface last heard, for a widget
/// drawn while one is: only a change to them is announced.
pub(crate) fn held_modifiers() -> cosmic::iced::keyboard::Modifiers {
    HELD_MODIFIERS.get()
}

/// Whether the last thing a [`notes_input`] surface saw the reader do was
/// press Tab or Shift+Tab, so that focus arriving now is their step, rather
/// than the application's answer to a click, a shortcut or the pointer
/// entering a pane. A modifier pressed alone changes nothing.
pub fn focus_stepped_last() -> bool {
    FOCUS_STEPPED_LAST.get()
}

/// The popover the last key was pressed in, by the control it returns the
/// keyboard to, or `None` for a key the window beneath took.
pub fn key_popover() -> Option<Id> {
    KEY_POPOVER.with(|popover| popover.borrow().clone())
}

/// The control that the reader's last press was on, if they pressed it with
/// Enter, Space or an assistive technology: where the keyboard goes back to
/// once what that press opened closes. An item they choose with a key from the
/// menu that a key opened on a control counts as a press of that control.
/// `None` after any other key and after the pointer, which draws no ring to go
/// back to.
pub fn key_pressed_control() -> Option<Id> {
    KEY_PRESSED_CONTROL.with(|control| control.borrow().clone())
}

/// Lets the next Tab or Shift+Tab that finds nothing focused move on from
/// `control` as if it held focus, without focusing it: as a browser keeps
/// the place a click left, so a control the pointer used draws no ring.
/// A popover closed with the pointer leaves its opener here.
///
/// It serves only that next key. Any other key or press forgets it, as
/// the window losing focus does; a modifier pressed alone, such as the
/// Shift of Shift+Tab, does not.
pub fn continue_tab_from(control: Id) {
    TAB_START.set(Some(NextTab::From(control)));
}

/// Has the next Tab go to `control`, whatever holds focus then: a shortcut
/// that shows something beside what is being typed in leaves the keyboard
/// where it is, and Tab leads into what it showed. Any other key or press
/// forgets it, as with [`continue_tab_from`], and a control that takes Tab for
/// itself, as a terminal does, keeps it.
pub fn lead_tab_to(control: Id) {
    TAB_START.set(Some(NextTab::To(control)));
}

/// Leaves the keyboard on `control`, which the person's press acted on or
/// moved to. After a key, that focuses it. After the pointer, which draws
/// no ring, nothing holds focus any more, and the next Tab goes on from it
/// as with [`continue_tab_from`].
pub fn leave_keyboard_on<T: Send + 'static>(control: Id) -> cosmic::iced::Task<T> {
    if pointer_pressed_last() {
        continue_tab_from(control);
        cosmic::iced::advanced::widget::operate(operation::focusable::unfocus())
    } else {
        cosmic::iced::widget::operation::focus(control)
    }
}

/// Moves the keyboard to `next`, which took the place of the control just
/// pressed, as the first row of a list's next page does, and scrolls to it if
/// it isn't in view. A click leaves the keyboard where it was.
pub fn hand_keyboard_to<T: Send + 'static>(next: Id) -> cosmic::iced::Task<T> {
    if pointer_pressed_last() {
        cosmic::iced::Task::none()
    } else {
        cosmic::iced::widget::operation::focus(next).chain(reveal_focused())
    }
}

/// Counts the stops Tab visits, as [`operation::focusable::focus_next`]
/// does, and how many come before `start`.
struct TabStart {
    start: Id,
    stops: usize,
    focused: bool,
    /// The stops before `start`, and whether it is one itself.
    found: Option<(usize, bool)>,
}

impl Operation for TabStart {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        use cosmic::iced::core::id::IdEq;
        let stop = state.is_focus_stop() || state.is_focused();
        self.focused |= state.is_focused();
        if self.found.is_none() && id.is_some_and(|id| IdEq::eq(&id.0, &self.start.0)) {
            self.found = Some((self.stops, stop));
        }
        self.stops += usize::from(stop);
    }
}

impl TabStart {
    /// The stop Tab, or Shift+Tab when `backwards`, reaches from `start`,
    /// wrapping at either end. None when `start` isn't here, there is no
    /// stop, or a control already has focus, from which the window's own
    /// traversal moves on.
    fn target(&self, backwards: bool) -> Option<usize> {
        let (before, is_stop) = self.found?;
        if self.focused || self.stops == 0 {
            return None;
        }
        Some(if backwards {
            (before + self.stops - 1) % self.stops
        } else {
            (before + usize::from(is_stop)) % self.stops
        })
    }

    /// `start` itself, when it is a stop here.
    fn at_start(&self) -> Option<usize> {
        self.found
            .and_then(|(before, is_stop)| is_stop.then_some(before))
    }
}

/// Focuses the `target`th stop Tab visits, and no other.
struct FocusStop {
    target: usize,
    index: usize,
}

impl Operation for FocusStop {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if !(state.is_focus_stop() || state.is_focused()) {
            return;
        }
        if self.index == self.target {
            state.focus();
        } else if state.is_focused() {
            state.unfocus();
        }
        self.index += 1;
    }
}

/// Whether `event` presses Tab or Shift+Tab, and which.
fn tab_step(event: &Event) -> Option<bool> {
    use cosmic::iced::keyboard::{self, key::Named};
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modifiers,
            ..
        }) if !(modifiers.control() || modifiers.alt() || modifiers.logo()) => {
            Some(modifiers.shift())
        }
        _ => None,
    }
}

/// A modifier pressed on its own, which [`continue_tab_from`]'s place
/// outlasts.
fn is_modifier_press(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, key::Named};
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(
                Named::Shift
                    | Named::Control
                    | Named::Alt
                    | Named::AltGraph
                    | Named::Super
                    | Named::Meta
                    | Named::Hyper
            ),
            ..
        })
    )
}

/// Keeps every key from the layers beneath a transient surface that the
/// application's keyboard subscription drives, so a key that steers or
/// dismisses it is not also typed into the pane it covers.
pub fn keyboard_modal<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::KeyboardModal,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Keeps Tab, Shift+Tab and the Left and Right arrows moving keyboard focus
/// among the controls inside `content`, wrapping at either end, so a dialog's
/// choices are one key apart and focus never wanders to the window behind it.
/// A key a focused control claimed, such as an arrow in a text field, is left
/// to that control.
pub fn focus_scope<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::FocusScope { form: false },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Tells a screen reader that `content` is a dialog, named by its title, the
/// first words in it. The reader hears the title as the keyboard comes in, and
/// again when another dialog takes this one's place, whose controls may be the
/// ones the keyboard was on. It is kept in the dialog while the keyboard is on
/// none of its controls.
///
/// Escape is the dialog's whatever in it has the keyboard, ahead of a field
/// that would only blur itself and of everything beneath the dialog. A menu
/// or picker open in it takes the key first. `on_escape` answers a press; one
/// held down, as from the menu it closed, answers nothing more.
pub fn dialog<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    on_escape: impl Fn() -> Message + 'a,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Dialog,
        tip: None,
        on_focused_key: Some(Box::new(move |event| {
            matches!(
                event,
                cosmic::iced::keyboard::Event::KeyPressed { repeat: false, .. }
            )
            .then(&on_escape)
        })),
    }
    .into()
}

/// Keeps Tab and Shift+Tab moving keyboard focus among the controls inside
/// `content`, wrapping at either end, for a form drawn over the window, such
/// as a page of the command palette, whose last field would otherwise hand
/// focus to the window behind it. Unlike [`focus_scope`], every other key
/// reaches its fields as typed: the arrows move a caret, a held Space
/// repeats and typing keeps a field's focus.
pub fn form_focus_scope<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::FocusScope { form: true },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Lets Space press whichever button inside `content` holds focus before
/// anything around it sees the key, for a row of controls whose surroundings
/// use Space themselves; elsewhere the window does so: see [`window_input`].
/// A held Space presses once, and Space on a focused button that can't act
/// presses nothing; neither is typed elsewhere. A Space a focused text field
/// typed is its own, and one with nothing inside focused is left for the
/// window.
pub fn space_presses<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::SpacePresses,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Presses a button inside `content` once however long Enter is held on it,
/// for one whose press puts another like it in its place, and not at all by a
/// key that [`rest_answer_key`] has do nothing. The window keeps a held Space
/// from pressing again: see [`window_input`].
pub fn presses_once<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::PressesOnce,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Whether Tab within a scope stops on a control. Selectable text is none,
/// though a click focuses it: it is for the pointer to copy from, not a stop
/// on the way between a dialog's choices. A disabled button is no stop either,
/// unless it holds focus, so Tab moves on from it.
fn is_scope_stop(id: Option<&Id>, state: &dyn operation::Focusable) -> bool {
    id.is_some() && state.is_control() && (state.is_focus_stop() || state.is_focused())
}

/// Counts the stops in a subtree and finds the focused one.
#[derive(Default)]
struct ScopeFocus {
    count: usize,
    focused: Option<usize>,
}

impl Operation for ScopeFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if !is_scope_stop(id, state) {
            return;
        }
        if state.is_focused() {
            self.focused = Some(self.count);
        }
        self.count += 1;
    }
}

/// Whether any control beneath a [`focus_holding_layer`] is focused, and
/// which text field, if one is.
#[derive(Default)]
struct HeldFocus {
    any: bool,
    /// The last focused control seen; a text field reports itself as
    /// focusable and then as a text input under the same ID.
    focused: Option<Id>,
    text_field: Option<Id>,
}

impl HeldFocus {
    fn of<Message>(
        element: &mut Element<'_, Message>,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Self {
        let mut focus = Self::default();
        element
            .as_widget_mut()
            .operate(tree, layout, renderer, &mut focus);
        focus
    }
}

impl Operation for HeldFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let focused = state.is_focused();
        self.any |= focused;
        self.focused = id.filter(|_| focused).cloned();
    }
    fn text_input(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        _state: &mut dyn operation::TextInput,
    ) {
        if id.is_some() && self.focused.as_ref() == id {
            self.text_field = id.cloned();
        }
    }
}

/// The clipboard as seen beneath a [`focus_holding_layer`] during a press:
/// everything but a read passes through, such as a finished selection
/// becoming the primary selection, but every read finds nothing, so a
/// middle click pastes no primary selection into a field or terminal that
/// keeps no keyboard.
struct Unreadable<'a>(&'a mut dyn Clipboard);

impl Clipboard for Unreadable<'_> {
    fn read_text(
        &self,
        _kind: cosmic::iced::advanced::clipboard::Kind,
        reply: Box<dyn FnOnce(Option<String>) + Send>,
    ) {
        reply(None);
    }
    fn write(&mut self, kind: cosmic::iced::advanced::clipboard::Kind, contents: String) {
        self.0.write(kind, contents);
    }
    fn write_data(
        &mut self,
        kind: cosmic::iced::advanced::clipboard::Kind,
        contents: cosmic::iced::clipboard::mime::ClipboardStoreData<
            Box<dyn Send + Sync + 'static + cosmic::iced::clipboard::mime::AsMimeTypes>,
        >,
    ) {
        self.0.write_data(kind, contents);
    }
    fn register_dnd_destination(
        &self,
        surface: cosmic::iced::clipboard::dnd::DndSurface,
        rectangles: Vec<cosmic::iced::clipboard::dnd::DndDestinationRectangle>,
    ) {
        self.0.register_dnd_destination(surface, rectangles);
    }
    fn set_action(&self, action: cosmic::iced::clipboard::dnd::DndAction) {
        self.0.set_action(action);
    }
    fn start_dnd(
        &mut self,
        internal: bool,
        source_surface: Option<cosmic::iced::advanced::clipboard::DndSource>,
        icon_surface: Option<cosmic::iced::advanced::clipboard::DynIconSurface>,
        content: Box<dyn cosmic::iced::clipboard::mime::AsMimeTypes + Send + 'static>,
        actions: cosmic::iced::clipboard::dnd::DndAction,
    ) {
        self.0
            .start_dnd(internal, source_surface, icon_surface, content, actions);
    }
    fn end_dnd(&self) {
        self.0.end_dnd();
    }
    fn request_logical_window_size(&self, width: f32, height: f32) {
        self.0.request_logical_window_size(width, height);
    }
}

/// Focuses the subtree's `target`th stop and no other control.
struct FocusNth {
    target: usize,
    index: usize,
}

impl Operation for FocusNth {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let stop = is_scope_stop(id, state);
        if stop && self.index == self.target {
            state.focus();
        } else {
            state.unfocus();
        }
        self.index += usize::from(stop);
    }
}

/// Where Tab, Shift+Tab, Left or Right moves focus within a scope.
fn scope_step(event: &Event) -> Option<bool> {
    use cosmic::iced::keyboard::{self, key::Named};
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(key),
        modifiers,
        ..
    }) = event
    else {
        return None;
    };
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    match key {
        Named::Tab => Some(modifiers.shift()),
        Named::ArrowLeft if !modifiers.shift() => Some(true),
        Named::ArrowRight if !modifiers.shift() => Some(false),
        _ => None,
    }
}

/// A press of Tab, with or without Shift.
fn is_tab(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, key::Named};
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            ..
        })
    )
}

/// Enter or Space, held down or not.
fn is_activation(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, key::Named};
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { key, .. })
            if *key == keyboard::Key::Named(Named::Enter)
                || *key == keyboard::Key::Character(" ".into())
    )
}

/// Enter, Space or Escape: what answers a question or presses a control, and
/// moves the keyboard to none.
fn is_answer(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, key::Named};
    is_activation(event)
        || matches!(
            event,
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(Named::Escape),
                ..
            })
        )
}

/// A key held down long enough to repeat Enter or Space.
fn is_held_activation(event: &Event) -> bool {
    use cosmic::iced::keyboard;
    is_activation(event)
        && matches!(
            event,
            Event::Keyboard(keyboard::Event::KeyPressed { repeat: true, .. })
        )
}

/// A printable key other than Space, pressed without a command modifier.
fn is_typed_text(event: &Event) -> bool {
    use cosmic::iced::keyboard;
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(character),
            modifiers,
            ..
        }) if character.as_str() != " "
            && !is_chord(*modifiers)
    )
}

/// Whether `event` is a Space pressed alone, not a repeat of one held down.
pub fn is_space(event: &cosmic::iced::keyboard::Event) -> bool {
    use cosmic::iced::keyboard;
    matches!(
        event,
        keyboard::Event::KeyPressed { key, modifiers, repeat: false, .. }
            if modifiers.is_empty() && *key == keyboard::Key::Character(" ".into())
    )
}

/// Whether `event` is Down pressed alone, which goes from a control into what
/// it heads: from a pane's tab into the pane, or from a strip to its list.
pub fn is_plain_down(event: &cosmic::iced::keyboard::Event) -> bool {
    use cosmic::iced::keyboard;
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            modifiers,
            ..
        } if modifiers.is_empty()
    )
}

/// Whether `event` is Escape pressed alone.
pub fn is_plain_escape(event: &cosmic::iced::keyboard::Event) -> bool {
    use cosmic::iced::keyboard;
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modifiers,
            ..
        } if modifiers.is_empty()
    )
}

/// An unmodified Space press restated as Enter, the key that presses a
/// focused button.
fn space_as_enter(event: &Event) -> Option<Event> {
    use cosmic::iced::keyboard::{self, key::Named};
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(character),
        physical_key,
        location,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        return None;
    };
    if character.as_str() != " "
        || modifiers.control()
        || modifiers.alt()
        || modifiers.logo()
        || modifiers.shift()
    {
        return None;
    }
    let enter = keyboard::Key::Named(Named::Enter);
    Some(Event::Keyboard(keyboard::Event::KeyPressed {
        key: enter.clone(),
        modified_key: enter,
        physical_key: *physical_key,
        location: *location,
        modifiers: *modifiers,
        text: None,
        repeat: *repeat,
    }))
}

/// Tells assistive technology whether a toggle button is pressed. The
/// pinned COSMIC button draws `selected` but does not announce it, so a
/// toggle with a fixed name, such as a filter or show/hide control, would
/// otherwise read the same in both states.
pub fn pressed<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    pressed: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Pressed {
            pressed,
            radio: false,
        },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Tells assistive technology whether what a button opens and closes is
/// open. The button's name says what it opens, and the state says the rest,
/// so the name needs no "Expand" or "Collapse".
pub fn expanded<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    open: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Expanded(open),
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Tells assistive technology that a button is one of a list's mutually
/// exclusive choices, and whether it is the one chosen: a radio button,
/// which the pinned COSMIC button can neither be nor say it is checked.
pub fn radio<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    checked: bool,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Pressed {
            pressed: checked,
            radio: true,
        },
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Blocks click-through without hiding the child's accessibility tree.
pub fn opaque<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Opaque,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Two visual layers with front-first input and complete accessibility traversal.
/// The pinned upstream Stack drops accessibility nodes for all descendants.
pub fn layer<'a, Message: 'a>(
    base: Element<'a, Message>,
    front: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Layers {
        children: [base, front],
        front_exclusive: false,
        base_shows: true,
        front_holds_focus: false,
    })
}

/// `content`, a transient surface such as the command palette, over the
/// rest of its region, which is inert while it is up: a press of any button
/// there, Back and Forward included, or a touch, only `dismiss`es it, as
/// a palette in VS Code or Zed closes on a click away, and nothing beneath
/// answers the press or shows a hover meanwhile. Placed as the front of a layer, such as
/// [`focus_holding_layer`], the press's release stays with the front too,
/// so it opens no context menu beneath once the surface has closed. Wrap
/// the surface itself in [`opaque`] so its own presses, such as on its
/// padding, stay with it rather than reaching the backdrop.
///
/// With no `dismiss`, as while a dialog beneath has the reader's attention,
/// presses beyond `content` go on to what they are over; `content` keeps
/// its state either way.
pub fn click_away<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    dismiss: Option<Message>,
) -> Element<'a, Message> {
    let space = || {
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .height(Length::Fill)
    };
    let backdrop = match dismiss {
        Some(dismiss) => dismissing_backdrop(space(), dismiss),
        None => space().into(),
    };
    layer(backdrop, content.into())
}

/// `front` over `base` as [`layer`] does, but while `holds_focus`, as for
/// the command palette, the keyboard stays with `front`: a press on `base`
/// still does what it would, but no control there keeps keyboard focus from
/// it, and a control in `front` that lost focus to the press has it back.
/// Without this, a field in `base` that the press reached, such as a pane's
/// find field above the palette, takes the caret though `front` holds back
/// every key it would read.
///
/// A press that reaches a text field in `base` does nothing there: what it
/// published, such as the field's `on_focus`, is dropped with the focus, so
/// no app state records a focus the field never keeps (its `on_unfocus`
/// doesn't fire for this). A press in `base` reads nothing from the
/// clipboard either, so a middle click pastes no primary selection beneath
/// `front`. A popup `base` raised, such as a picker, is asked to close as
/// `front` takes the keyboard, as a press outside it would close it, so it
/// doesn't come back once `front` lets go; until it has, it isn't drawn
/// over `front` or answering presses.
pub fn focus_holding_layer<'a, Message: 'a>(
    base: Element<'a, Message>,
    front: Element<'a, Message>,
    holds_focus: bool,
) -> Element<'a, Message> {
    Element::new(Layers {
        children: [base, front],
        front_exclusive: false,
        base_shows: true,
        front_holds_focus: holds_focus,
    })
}

/// As [`focus_holding_layer`], and while `front_exclusive` the front owns
/// input, keyboard traversal, accessibility and drag destinations as
/// [`covering_layer`] does while keeping `base` drawn beneath it.
///
/// Keeping one [`Layers`] node whether `front_exclusive` is set or not
/// preserves retained widget state in both layers across the transition.
pub fn focus_holding_covering_layer<'a, Message: 'a>(
    base: Element<'a, Message>,
    front: Element<'a, Message>,
    holds_focus: bool,
    front_exclusive: bool,
) -> Element<'a, Message> {
    Element::new(Layers {
        children: [base, front],
        front_exclusive,
        base_shows: true,
        front_holds_focus: holds_focus,
    })
}

/// Retain the base tree while a pane-local chooser owns input, accessibility
/// and drawing. A stable second slot prevents opening/closing it from replacing
/// the transcript, and nothing of the base, such as a scrollbar beside a
/// narrower chooser, shows or answers the pointer while it is covered.
pub fn exclusive_layer<'a, Message: 'a>(
    base: Element<'a, Message>,
    front: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let front_exclusive = front.is_some();
    Element::new(Layers {
        children: [
            base,
            front.unwrap_or_else(|| cosmic::iced::widget::Space::new().into()),
        ],
        front_exclusive,
        base_shows: !front_exclusive,
        front_holds_focus: false,
    })
}

/// `front` over `base` as a modal over its region: `front` owns input,
/// focus and accessibility as with [`exclusive_layer`], while `base` stays
/// drawn beneath it, inert, so a front that covers only part of the region
/// leaves what it is over in view rather than blanking it.
pub fn covering_layer<'a, Message: 'a>(
    base: Element<'a, Message>,
    front: Element<'a, Message>,
) -> Element<'a, Message> {
    Element::new(Layers {
        children: [base, front],
        front_exclusive: true,
        base_shows: true,
        front_holds_focus: false,
    })
}

struct Layers<'a, Message> {
    children: [Element<'a, Message>; 2],
    front_exclusive: bool,
    /// Whether `draw` paints the base; an exclusive front without it
    /// hides the base entirely.
    base_shows: bool,
    /// Whether no control in the base keeps focus from a press: see
    /// [`focus_holding_layer`].
    front_holds_focus: bool,
}

/// A press the front of a [`Layers`] took, whose release is the front's too.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Button(mouse::Button),
    Finger(cosmic::iced::touch::Finger),
}

impl Held {
    fn pressed(event: &Event) -> Option<Self> {
        use cosmic::iced::touch;
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(button)) => Some(Self::Button(*button)),
            Event::Touch(touch::Event::FingerPressed { id, .. }) => Some(Self::Finger(*id)),
            _ => None,
        }
    }

    fn released(event: &Event) -> Option<Self> {
        use cosmic::iced::touch;
        match event {
            Event::Mouse(mouse::Event::ButtonReleased(button)) => Some(Self::Button(*button)),
            Event::Touch(
                touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. },
            ) => Some(Self::Finger(*id)),
            _ => None,
        }
    }
}

/// The presses the front of a [`Layers`] took and hasn't seen let go. Their
/// releases go to the front alone, even once it has closed: a press that
/// dismissed it, such as a right press beyond the command palette, would
/// otherwise end in the base, where a release opens a context menu.
///
/// Beside them, whether the front held the keyboard when it last saw an
/// event: a front that has just taken it closes the popups raised beneath
/// it, see [`raised`].
#[derive(Default)]
struct FrontPresses(Vec<Held>, bool);

impl Drop for FrontPresses {
    /// A front gone while it held the keyboard, with its window or its
    /// place in the view, holds it no longer.
    fn drop(&mut self) {
        if self.1 {
            raised::front_released();
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Layers<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<FrontPresses>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(FrontPresses::default())
    }
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut self.children);
    }
    fn size(&self) -> Size<Length> {
        self.children[0].as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let base = self.children[0]
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let size = base.size();
        let front = self.children[1].as_widget_mut().layout(
            &mut tree.children[1],
            renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        layout::Node::with_children(size, vec![base, front])
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for (index, ((child, tree), layout)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(
                    layout
                        .children()
                        .map(|child| child.with_virtual_offset(layout.virtual_offset())),
                )
                .enumerate()
            {
                if self.front_exclusive && index == 0 {
                    // The retained subtree must not keep a second focused
                    // control when the chooser takes the keyboard.
                    child.as_widget_mut().operate(
                        tree,
                        layout,
                        renderer,
                        &mut operation::focusable::unfocus::<()>(),
                    );
                    continue;
                }
                child
                    .as_widget_mut()
                    .operate(tree, layout, renderer, operation);
            }
        });
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        mut cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let held = &mut tree.state.downcast_mut::<FrontPresses>().1;
        if std::mem::replace(held, self.front_holds_focus) != self.front_holds_focus {
            if !self.front_holds_focus {
                raised::front_released();
            }
            // A popup raised beneath, such as a chat's account picker, would
            // wait hidden for the front to close and come back then, to be
            // closed with a second click: the front takes its place instead.
            if self.front_holds_focus {
                let mut close = raised::CloseRaised::default();
                self.children[0].as_widget_mut().operate(
                    &mut tree.children[0],
                    layout
                        .children()
                        .next()
                        .expect("layer base")
                        .with_virtual_offset(layout.virtual_offset()),
                    renderer,
                    &mut close,
                );
                if close.asked > 0 {
                    // A context menu closed itself in place.
                    shell.invalidate_layout();
                    shell.request_redraw();
                }
            }
        }
        let taken = &mut tree.state.downcast_mut::<FrontPresses>().0;
        // A release the window never saw, as the pointer left it or the
        // window lost the keyboard, is given up on.
        if matches!(
            event,
            Event::Mouse(mouse::Event::CursorLeft) | Event::Window(window::Event::Unfocused)
        ) {
            taken.clear();
        }
        if let Some(released) = Held::released(event)
            && let Some(at) = taken.iter().position(|held| *held == released)
        {
            taken.swap_remove(at);
            let front = layout
                .children()
                .nth(1)
                .expect("layer front")
                .with_virtual_offset(layout.virtual_offset());
            self.children[1].as_widget_mut().update(
                &mut tree.children[1],
                event,
                front,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
            shell.capture_event();
            return;
        }
        let pressed = Held::pressed(event);
        // A press says its button was let go of since, wherever that went,
        // as when an overlay or a covering layer above took the release.
        if let Some(pressed) = pressed {
            tree.state
                .downcast_mut::<FrontPresses>()
                .0
                .retain(|held| *held != pressed);
        }
        let pressed = pressed.filter(|_| !shell.is_event_captured());
        let mut front_took = false;
        if self.front_exclusive
            && matches!(
                event,
                Event::Keyboard(cosmic::iced::keyboard::Event::ModifiersChanged(_))
            )
        {
            // Releases can arrive while the covering layer is closing. Keep
            // retained widgets' modifier state current without dispatching
            // hidden actions or consuming the visible layer's event.
            self.children[0].as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout
                    .children()
                    .next()
                    .expect("layer base")
                    .with_virtual_offset(layout.virtual_offset()),
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                &mut Shell::new(&mut Vec::new()),
                viewport,
            );
        }
        if self.front_exclusive
            && self.base_shows
            && matches!(
                event,
                Event::Window(cosmic::iced::window::Event::RedrawRequested(_))
            )
        {
            // A base drawn beneath the front keeps animating, such as an
            // activity spinner, though it answers nothing: only the frames
            // it asks for leave its scratch shell.
            let mut ignored = Vec::new();
            let mut scratch = Shell::new(&mut ignored);
            self.children[0].as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout
                    .children()
                    .next()
                    .expect("layer base")
                    .with_virtual_offset(layout.virtual_offset()),
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                &mut scratch,
                viewport,
            );
            shell.request_redraw_at(scratch.redraw_request());
            shell.request_animation(scratch.animation_request());
        }
        let over = cursor.is_over(layout.bounds());
        let exclusive_viewport = layout.bounds().intersection(viewport).unwrap_or_default();
        if self.front_exclusive && !over {
            cursor = mouse::Cursor::Unavailable;
        }
        let viewport = if self.front_exclusive {
            &exclusive_viewport
        } else {
            viewport
        };
        let holding = self.front_holds_focus
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
            );
        let layouts = || {
            let mut layouts = layout
                .children()
                .map(|child| child.with_virtual_offset(layout.virtual_offset()));
            let base = layouts.next().expect("layer base");
            (base, layouts.next().expect("layer front"))
        };
        if self.front_holds_focus
            && matches!(
                event,
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { .. })
            )
        {
            // Something beneath took the keyboard without a press, such as
            // a filter its button opened and focused: the key, and the
            // keyboard, go back to the front.
            let (base, front) = layouts();
            if HeldFocus::of(&mut self.children[0], &mut tree.children[0], base, renderer).any {
                self.children[0].as_widget_mut().operate(
                    &mut tree.children[0],
                    base,
                    renderer,
                    &mut operation::focusable::unfocus::<()>(),
                );
                self.children[1].as_widget_mut().operate(
                    &mut tree.children[1],
                    front,
                    renderer,
                    &mut FocusNth {
                        target: 0,
                        index: 0,
                    },
                );
                shell.request_redraw();
            }
        }
        // The text field focused beneath before a held press, if any, so
        // that only a field the press itself focused counts as reached.
        let before = if holding {
            HeldFocus::of(
                &mut self.children[0],
                &mut tree.children[0],
                layouts().0,
                renderer,
            )
        } else {
            HeldFocus::default()
        };
        let front_focus = holding.then(|| {
            let mut place = ScopeFocus::default();
            self.children[1].as_widget_mut().operate(
                &mut tree.children[1],
                layouts().1,
                renderer,
                &mut place,
            );
            place.focused
        });
        // What a held press publishes beneath the front waits here until it
        // is known whether the press reached a text field: see below.
        let mut held_messages = Vec::new();
        let mut held_shell = None;
        'dispatch: for (index, ((child, tree), layout)) in self
            .children
            .iter_mut()
            .zip(tree.children.iter_mut())
            .zip(
                layout
                    .children()
                    .map(|child| child.with_virtual_offset(layout.virtual_offset())),
            )
            .enumerate()
            .rev()
        {
            if front_focus.is_some() && index == 0 {
                // Nothing beneath takes the keyboard's text, including a
                // middle click's primary selection.
                let shell = held_shell.insert(Shell::new(&mut held_messages));
                child.as_widget_mut().update(
                    tree,
                    event,
                    layout,
                    cursor,
                    renderer,
                    &mut Unreadable(clipboard),
                    shell,
                    viewport,
                );
                break 'dispatch;
            }
            child.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
            front_took |= index == 1 && shell.is_event_captured();
            if self.front_exclusive || shell.is_event_captured() {
                break 'dispatch;
            }
            if over
                && !cursor.is_levitating()
                && child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
                    != mouse::Interaction::None
            {
                cursor = cursor.levitate();
            }
        }
        if front_took && let Some(pressed) = pressed {
            let taken = &mut tree.state.downcast_mut::<FrontPresses>().0;
            if !taken.contains(&pressed) {
                taken.push(pressed);
            }
        }
        let Some(front_focus) = front_focus else {
            return;
        };
        let (base, front) = layouts();
        let base_focus =
            HeldFocus::of(&mut self.children[0], &mut tree.children[0], base, renderer);
        if let Some(held) = held_shell {
            shell.request_redraw_at(held.redraw_request());
            shell.request_animation(held.animation_request());
            if held.is_event_captured() {
                shell.capture_event();
            }
            if held.is_layout_invalid() {
                shell.invalidate_layout();
            }
            if held.are_widgets_invalid() {
                shell.invalidate_widgets();
            }
            shell.input_method_mut().merge(held.input_method());
        }
        // A text field the press reached gets no keyboard to answer, so
        // nothing it reported, such as its `on_focus`, happened: the app
        // would otherwise remember a focus that it never sees revoked.
        if base_focus.text_field.is_none() || base_focus.text_field == before.text_field {
            for message in held_messages {
                shell.publish(message);
            }
        }
        let mut now = ScopeFocus::default();
        self.children[1]
            .as_widget_mut()
            .operate(&mut tree.children[1], front, renderer, &mut now);
        if base_focus.any {
            self.children[0].as_widget_mut().operate(
                &mut tree.children[0],
                base,
                renderer,
                &mut operation::focusable::unfocus::<()>(),
            );
            shell.request_redraw();
        }
        // A press that took focus from the front, wherever it landed but on
        // another of the front's controls, gives it back; one beneath that
        // finds the keyboard already taken from the front returns it.
        let target = match front_focus {
            Some(target) => Some(target),
            None => before.any.then_some(0),
        };
        if let (Some(target), None) = (target, now.focused) {
            self.children[1].as_widget_mut().operate(
                &mut tree.children[1],
                front,
                renderer,
                &mut FocusNth { target, index: 0 },
            );
            shell.request_redraw();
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
        self.children
            .iter()
            .rev()
            .zip(tree.children.iter().rev())
            .zip(
                layout
                    .children()
                    .rev()
                    .map(|child| child.with_virtual_offset(layout.virtual_offset())),
            )
            .take(if self.front_exclusive { 1 } else { 2 })
            .map(|((child, tree), layout)| {
                child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .find(|interaction| *interaction != mouse::Interaction::None)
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
        if layout.bounds().intersection(viewport).is_none() {
            return;
        }
        let mut layouts = layout
            .children()
            .map(|child| child.with_virtual_offset(layout.virtual_offset()));
        let base = layouts.next().expect("base layer");
        let front = layouts.next().expect("front layer");
        if self.front_exclusive && self.base_shows {
            // Inert beneath the front: nothing in it shows a hover.
            self.children[0].as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                base,
                mouse::Cursor::Unavailable,
                viewport,
            );
        } else if !self.front_exclusive {
            let front_active = self.children[1].as_widget().mouse_interaction(
                &tree.children[1],
                front,
                cursor,
                viewport,
                renderer,
            ) != mouse::Interaction::None;
            self.children[0].as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                base,
                if front_active {
                    mouse::Cursor::Unavailable
                } else {
                    cursor
                },
                viewport,
            );
        }
        let front_viewport = if self.front_exclusive {
            layout.bounds().intersection(viewport).unwrap_or_default()
        } else {
            *viewport
        };
        renderer.with_layer(front_viewport, |renderer| {
            self.children[1].as_widget().draw(
                &tree.children[1],
                renderer,
                theme,
                style,
                front,
                cursor,
                &front_viewport,
            )
        });
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        // A popup raised from the base, such as a chat's account picker,
        // would draw over a front that holds the keyboard and take presses
        // and focus from it, so it waits, kept, until the front lets go.
        if self.front_exclusive || self.front_holds_focus {
            return self.children[1].as_widget_mut().overlay(
                &mut tree.children[1],
                layout.children().nth(1).expect("front layer"),
                renderer,
                viewport,
                translation,
            );
        }
        overlay::from_children(
            &mut self.children,
            tree,
            layout,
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
        iced_accessibility::A11yTree::join(
            self.children
                .iter()
                .zip(&tree.children)
                .zip(
                    layout
                        .children()
                        .map(|child| child.with_virtual_offset(layout.virtual_offset())),
                )
                .enumerate()
                .filter(|(index, _)| !self.front_exclusive || *index == 1)
                .map(|(_, ((child, tree), layout))| {
                    child.as_widget().a11y_nodes(layout, tree, cursor)
                }),
        )
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        for (index, ((child, tree), child_layout)) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .enumerate()
        {
            if self.front_exclusive && index == 0 {
                continue;
            }
            child.as_widget().drag_destinations(
                tree,
                child_layout.with_virtual_offset(layout.virtual_offset()),
                renderer,
                destinations,
            );
        }
    }
}

struct WheelInput<'a, Message> {
    content: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for WheelInput<'_, Message> {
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
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout.with_virtual_offset(layout.virtual_offset()),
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
        let remapped;
        let event = match event {
            Event::Mouse(mouse::Event::WheelScrolled { delta })
                if cursor.is_over(layout.bounds()) =>
            {
                remapped = wheel_as_horizontal(*delta);
                &remapped
            }
            other => other,
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout.with_virtual_offset(layout.virtual_offset()),
            cursor,
            renderer,
            clipboard,
            shell,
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout.with_virtual_offset(layout.virtual_offset()),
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
            layout.with_virtual_offset(layout.virtual_offset()),
            cursor,
            viewport,
        )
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
            layout.with_virtual_offset(layout.virtual_offset()),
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
        self.content.as_widget().a11y_nodes(
            layout.with_virtual_offset(layout.virtual_offset()),
            &tree.children[0],
            cursor,
        )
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
            layout.with_virtual_offset(layout.virtual_offset()),
            renderer,
            destinations,
        );
    }
}

/// How far an overflow fade reaches into a scrolling strip: about one line
/// of body text, or the end of a tab label. Code that scrolls something into
/// view keeps it this far from an edge that may be fading.
pub const OVERFLOW_FADE: f32 = 24.0;

enum Kind {
    A11yTarget,
    KeyboardList(bool),
    /// For one control inside, or any of them.
    FocusedKey(Option<Id>),
    ListRow,
    ListEntry,
    TabHistory(Option<[Option<crate::settings::ShortcutBinding>; 2]>),
    Hover,
    ContextMenu,
    Fade(f32),
    Tooltip,
    DriveAnimation(bool),
    RevealWidth {
        width: f32,
        progress: f32,
        leading: bool,
    },
    Opaque,
    /// A toggle button's pressed state, or a radio button's checked one.
    Pressed {
        pressed: bool,
        radio: bool,
    },
    /// What a screen reader is told of the controls: see
    /// [`describe_controls`].
    DescribeControls(Option<String>),
    /// Whether what a button opens is open: see [`expanded`].
    Expanded(bool),
    KeyboardModal,
    /// A dialog to a screen reader: see [`dialog`].
    Dialog,
    UnclaimedKey(Focus),
    /// Says where the keyboard goes when the control goes away.
    Passing(Passing),
    /// Names the control for [`retain_row_focus`].
    Marked(RowMark),
    /// The content of a list row's button: see [`row_content`].
    RowContent(RowMark),
    KeyOutOfView {
        /// The controls that take no key unseen.
        controls: Vec<Id>,
    },
    /// Keeps focus among its controls; a `form` only for Tab: see
    /// [`form_focus_scope`].
    FocusScope {
        form: bool,
    },
    SpacePresses,
    /// See [`presses_once`].
    PressesOnce,
    NotesInput {
        /// The popover this is the surface of, by its opener.
        popover: Option<Id>,
    },
    WindowInput {
        keyboard_nav: bool,
    },
    /// Offers every key to the window before the control that has the
    /// keyboard: see [`window_key`].
    WindowKey,
}

struct Effect<'a, Message> {
    content: Element<'a, Message>,
    kind: Kind,
    tip: Option<Tip<'a, Message>>,
    /// Asked about a key pressed while the content has the keyboard, and by
    /// [`Kind::WindowInput`] about a Tab it answered itself.
    on_focused_key: Option<Box<dyn Fn(&cosmic::iced::keyboard::Event) -> Option<Message> + 'a>>,
}

enum TipSource<'a> {
    Static(TipBody<'a>),
    Dynamic {
        generation: Box<dyn Fn() -> u64 + 'a>,
        build: Box<dyn Fn() -> TipBody<'static> + 'a>,
        built: Option<(u64, TipBody<'static>)>,
    },
}

impl TipSource<'_> {
    fn refresh(&mut self) -> bool {
        match self {
            Self::Static(_) => false,
            Self::Dynamic {
                generation,
                build,
                built,
            } => {
                let current = generation();
                if built.as_ref().is_some_and(|(seen, _)| *seen == current) {
                    return false;
                }
                *built = Some((current, build()));
                true
            }
        }
    }

    fn body(&self) -> &TipBody<'_> {
        match self {
            Self::Static(body) => body,
            Self::Dynamic { built, .. } => &built.as_ref().expect("dynamic tip refreshed").1,
        }
    }

    /// Hands `read` what the tip says now, whether or not it has been open.
    fn read_current<R>(&self, read: impl FnOnce(&TipBody<'_>) -> R) -> R {
        match self {
            Self::Static(body) => read(body),
            Self::Dynamic {
                generation,
                build,
                built,
            } => match built {
                Some((seen, body)) if *seen == generation() => read(body),
                _ => read(&build()),
            },
        }
    }
}

/// Whether a control's `name` already says `line` of its tip: the whole line,
/// but for a closing full stop and its capitals, as a phrase of its own.
/// "Close" is one in "Close, unsaved" and not in "Close other tabs", which
/// says something else.
fn name_says(name: &str, line: &str) -> bool {
    const SEPARATORS: [char; 7] = [',', ';', ':', '.', '·', '—', '–'];

    let name = name.to_ascii_lowercase();
    let line = line.trim();
    let phrase = line.strip_suffix('.').unwrap_or(line).to_ascii_lowercase();
    let starts = |before: &str| match before.chars().next_back() {
        None | Some('\n' | '(') => true,
        Some(last) => last.is_whitespace() && before.trim_end().ends_with(SEPARATORS),
    };
    let ends = |after: &str| {
        let mut rest = after.chars();
        match rest.next() {
            None | Some('\n' | ')') => true,
            Some(' ') => after.trim_start().starts_with(['·', '—', '–', '(']),
            Some(first) => {
                SEPARATORS.contains(&first) && rest.next().is_none_or(char::is_whitespace)
            }
        }
    };
    phrase.is_empty()
        || name
            .match_indices(phrase.as_str())
            .any(|(at, _)| starts(&name[..at]) && ends(&name[at + phrase.len()..]))
}

struct Tip<'a, Message> {
    source: TipSource<'a>,
    placement: TipPlacement,
    /// Whether the label says why the control is disabled, so it shows while
    /// the control is; see [`disabled_tooltip`].
    explains_disabled: bool,
    /// What a screen reader is told in place of what the tip shows; see
    /// [`tooltip_described`].
    spoken: Option<Cow<'a, str>>,
    /// The tip's surface, built when it first opens. A view names a tooltip
    /// for nearly every control and shows at most one of them, so the text,
    /// its container and their widget state are not built until then.
    content: Option<Element<'a, Message>>,
}

impl<Message> Tip<'_, Message> {
    /// Describes the control the tip is on by what the tip says, for a screen
    /// reader, which never opens it. The control is the only thing in
    /// `accessible`, or the only thing in it that can be used; a tip over
    /// several describes none of them.
    ///
    /// Nothing is said twice: a control that describes itself keeps its own
    /// words, and a line its name already has is left out, unless the tip
    /// came with the words to say. As the tip itself does, a disabled
    /// control's keeps quiet unless it says why.
    fn describe(&self, accessible: &mut iced_accessibility::A11yTree) {
        use iced_accessibility::accesskit::Action;

        let nodes = accessible.root_mut();
        let control = if nodes.len() == 1 {
            nodes.first_mut()
        } else {
            let mut controls = nodes.iter_mut().filter(|node| {
                let node = node.node();
                node.supports_action(Action::Click) || node.supports_action(Action::Focus)
            });
            let first = controls.next();
            first.filter(|_| controls.next().is_none())
        };
        let Some(control) = control else {
            return;
        };
        let node = control.node();
        // libcosmic's own buttons have an empty description unless given one.
        if node
            .description()
            .is_some_and(|said| !said.trim().is_empty())
            || !node.described_by().is_empty()
            || (node.is_disabled() && !self.explains_disabled)
        {
            return;
        }
        let description = if let Some(spoken) = &self.spoken {
            spoken.to_string()
        } else {
            let name = node.label().unwrap_or_default();
            self.source.read_current(|body| {
                let more = body.description().unwrap_or_default();
                body.title()
                    .lines()
                    .chain(more.lines())
                    .filter(|line| !name_says(name, line))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        };
        if !description.is_empty() {
            control.node_mut().set_description(description);
        }
    }
}

impl<'a, Message: 'a> Tip<'a, Message> {
    /// Initializes `content` and `children[1]` when opening a tip for the first
    /// time (or after a fresh view build). Leaves an already-open tip untouched
    /// so `draw()` / `operate()` never mutate content or tree out from under an
    /// already-computed `overlay.layout`.
    fn ensure_initialized(&mut self, children: &mut Vec<Tree>) {
        if let Some(content) = &self.content {
            if children.len() < 2 {
                children.push(Tree::new(content));
            }
            return;
        }
        if matches!(self.source, TipSource::Dynamic { built: None, .. }) {
            let _ = self.source.refresh();
        }
        let content = self.content.insert(match &self.source {
            TipSource::Static(label) => tip_content(label),
            TipSource::Dynamic { built, .. } => {
                tip_content(&built.as_ref().expect("dynamic tip initialized").1)
            }
        });
        if children.len() < 2 {
            children.push(Tree::new(&*content));
        } else {
            children[1].diff(&mut *content);
        }
    }

    /// Whether the tip, as worded now, has anything to open for.
    fn says_anything(&mut self) -> bool {
        if self.source.refresh() {
            self.content = None;
        }
        self.has_words()
    }

    /// Whether the tip has anything to show, as it was last worded: one that
    /// is open is worded anew only as it is laid out.
    fn has_words(&mut self) -> bool {
        if matches!(self.source, TipSource::Dynamic { built: None, .. }) {
            self.source.refresh();
        }
        !self.source.body().is_empty()
    }

    /// Refreshes a dynamic tip immediately before layout so `content`,
    /// `tip_tree`, and the returned layout node always belong to the same
    /// generation.
    fn refresh_into(&mut self, tip_tree: &mut Tree) -> &mut Element<'a, Message> {
        if self.source.refresh() {
            self.content = None;
        }
        let created = self.content.is_none();
        let content = self.content.get_or_insert_with(|| match &self.source {
            TipSource::Static(label) => tip_content(label),
            TipSource::Dynamic { built, .. } => {
                tip_content(&built.as_ref().expect("dynamic tip refreshed").1)
            }
        });
        if created {
            tip_tree.diff(&mut *content);
        }
        content
    }
}

/// What a tip's surface holds for `label`.
fn tip_content<'a, Message: 'a>(label: &TipBody<'a>) -> Element<'a, Message> {
    match label {
        TipBody::Text(label) => tip_label_surface(label.clone()),
        TipBody::Rich(tip) => rich_tip::surface(tip.clone()),
    }
}

/// What a tooltip's surface holds: its label, padded and wrapped.
fn tip_label_surface<'a, Message: 'a>(label: Cow<'a, str>) -> Element<'a, Message> {
    // The shell's type scale owns this size. Tooltip text is the whole
    // content of its surface rather than secondary metadata beside something
    // else, so it takes the body role; `design::caption` also mutes its
    // color, which an overlay with its own background must not do. A label
    // is often one long name, such as a file's or a path, which has no word
    // break to wrap at: it breaks between glyphs rather than running past
    // the tip's edge, where it would be cut off.
    cosmic::widget::container(
        crate::design::body(label).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph),
    )
    .class(crate::design::transparent())
    .padding([space::XS, space::S])
    .max_width(TIP_MAX_WIDTH)
    .into()
}

// Distinct tags prevent a positional diff from reusing a tooltip's clock as a
// hover/fade clock when a conditional wrapper changes kind.
struct HoverTag;

/// Whether `tree` is that of a [`hover`] overlay, for tests that a control
/// answers the pointer with one tint rather than two.
#[cfg(test)]
pub(crate) fn has_hover_overlay(tree: &tree::Tree) -> bool {
    tree.tag == tree::Tag::of::<HoverTag>() || tree.children.iter().any(has_hover_overlay)
}
struct A11yTargetTag;
struct TabHistoryTag;
struct KeyboardListTag;
struct FocusedKeyTag;
struct UnclaimedKeyTag;
struct KeyOutOfViewTag;
struct PassingTag;
struct MarkedTag;
struct RowContentTag;
struct ListRowTag;
struct FadeTag;
struct TooltipTag;

/// Whether the pointer is over a control under `element` that has a tooltip.
/// An unavailable control counts, though it has no pointer cursor of its own
/// and its tip may stay closed.
pub(crate) fn over_tooltip_control<Message>(
    element: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    cursor: mouse::Cursor,
    renderer: &Renderer,
) -> bool {
    struct At {
        point: Point,
        found: bool,
    }
    impl Operation for At {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            if !self.found {
                operate(self);
            }
        }
        fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
            // Only a tooltip offers this state.
            self.found |= state.is::<State>() && bounds.contains(self.point);
        }
    }
    let Some(point) = cursor.position() else {
        return false;
    };
    let mut at = At {
        // Tooltips report where they are drawn, not where they are laid out.
        point: point - layout.virtual_offset(),
        found: false,
    };
    element
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut at);
    at.found
}

#[cfg(test)]
pub(crate) fn has_tooltip(tree: &tree::Tree) -> bool {
    tree.tag == tree::Tag::of::<TooltipTag>() || tree.children.iter().any(has_tooltip)
}

/// How many tooltips under `tree` are open.
#[cfg(test)]
pub(crate) fn open_tooltips(tree: &tree::Tree) -> usize {
    let open = tree.tag == tree::Tag::of::<TooltipTag>()
        && tree.state.downcast_ref::<State>().tooltip.value();
    usize::from(open) + tree.children.iter().map(open_tooltips).sum::<usize>()
}

struct AnimationDriverTag;
struct OpaqueTag;
struct PressedTag;
struct DescribeControlsTag;
struct ExpandedTag;
struct DialogTag;

/// A dialog's node, the same for as long as one is shown, and the title it
/// opened with.
struct DialogNode {
    id: Id,
    opened_as: Option<String>,
    /// Whether it has shown another title since.
    renamed: Cell<bool>,
}
struct KeyboardModalTag;
struct FocusScopeTag;
struct SpacePressesTag;
struct PressesOnceTag;
struct ContextMenuTag;
struct RevealWidthTag;
struct NotesInputTag;
struct WindowKeyTag;

fn effect_layout<'a>(kind: &Kind, layout: Layout<'a>) -> Layout<'a> {
    if matches!(kind, Kind::RevealWidth { .. }) {
        layout
            .children()
            .next()
            .expect("revealed pane layout")
            .with_virtual_offset(layout.virtual_offset())
    } else {
        layout
    }
}

/// Where the pointer last was on a control whose press hid its tooltip, and
/// whether the pointer has since been
/// hidden from the control. A menu the press opened, or an ancestor gating
/// the cursor to its own region, reports no position without saying where
/// the pointer went; seeing it again anywhere but the press point means it
/// moved away and came back.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PressSuppression {
    at: Option<Point>,
    obscured: bool,
}

impl PressSuppression {
    /// Whether this cursor shows the pointer has left the control.
    fn released_by(&mut self, cursor: mouse::Cursor, bounds: Option<Rectangle>) -> bool {
        match cursor.position() {
            None => {
                self.obscured = true;
                false
            }
            Some(position) if !bounds.is_some_and(|bounds| bounds.contains(position)) => true,
            Some(position) if self.obscured => self.at != Some(position),
            // Follow the pointer until it is hidden: a context menu opens on
            // the release, which may land a pixel away from the press.
            Some(position) => {
                self.at = Some(position);
                false
            }
        }
    }
}

/// How long after a navigation key focus that reaches a control is still
/// the key's doing: the key's message moves focus in a task, which finishes
/// a frame or so after the key itself.
const FOCUS_SETTLE: Duration = Duration::from_millis(200);
/// How long keyboard focus rests on a control before its tip opens. Longer
/// than a resting pointer's wait, so tabbing along a toolbar flashes nothing.
const FOCUS_TIP_DELAY: Duration = Duration::from_millis(600);
/// How far the pointer moves before it takes over from the keyboard; a
/// pointer entering the window reports where it already was.
const POINTER_TAKEOVER: f32 = 4.0;

/// How many tips the pointer, and keyboard focus, have opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TipsOpened {
    pointer: u64,
    focus: u64,
}

thread_local! {
    /// The tips opened on this thread, which draws every tooltip a window
    /// has. One tip shows at a time: a tip that the pointer opened steps
    /// aside for one keyboard focus opens after it, and the other way round,
    /// since the newer is what the reader just asked for.
    static TIPS_OPENED: std::cell::Cell<TipsOpened> =
        const { std::cell::Cell::new(TipsOpened { pointer: 0, focus: 0 }) };
}

/// Whether a tip follows keyboard focus on its control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusTip {
    /// No key brought focus here, or focus is elsewhere.
    Off,
    /// A navigation key brought focus here at this time.
    Since(Instant),
    /// A key, the pointer or a press put the tip away until focus leaves.
    Dismissed,
}

/// Keyboard focus on a control with a tooltip. Focus a navigation key moves
/// onto the control opens its tip after a delay, as a resting pointer does.
/// Focus a click, a task or Escape gives it opens nothing: the pointer is
/// already there, or nobody asked to look.
#[derive(Clone, Copy, Debug)]
struct FocusTracker {
    /// Whether the control had focus when last asked.
    focused: bool,
    tip: FocusTip,
    /// When a navigation key last arrived.
    key_at: Option<Instant>,
    /// Where the pointer was when the tip began following focus.
    pointer: Option<Point>,
}

impl Default for FocusTracker {
    fn default() -> Self {
        Self {
            focused: false,
            tip: FocusTip::Off,
            key_at: None,
            pointer: None,
        }
    }
}

impl FocusTracker {
    fn settling(&self, now: Instant) -> bool {
        self.key_at
            .is_some_and(|key| now.saturating_duration_since(key) < FOCUS_SETTLE)
    }

    /// Whether `event` asks where focus is. Keys that may move focus ask,
    /// and every key while the control has focus; so do frames while a key
    /// settles or the tip follows focus. Typed text elsewhere costs a view's
    /// many tooltips nothing.
    fn asks(&self, event: &Event) -> bool {
        match event {
            Event::Keyboard(
                cosmic::iced::keyboard::Event::KeyPressed { .. }
                | cosmic::iced::keyboard::Event::KeyReleased { .. },
            ) => self.focused || moves_focus(event),
            Event::Window(window::Event::RedrawRequested(at)) => {
                self.settling(*at) || matches!(self.tip, FocusTip::Since(_))
            }
            _ => false,
        }
    }

    /// Takes the answer to where focus is. Returns whether the tip changed.
    fn observe(&mut self, focused: bool, now: Instant, pointer: Option<Point>) -> bool {
        let before = self.tip;
        let arrived = focused && !self.focused;
        self.focused = focused;
        if !focused {
            self.tip = FocusTip::Off;
        } else if arrived && self.settling(now) {
            self.tip = FocusTip::Since(now);
            self.pointer = pointer;
        }
        self.tip != before
    }

    /// A key reaching the control, after `observe` read where focus was
    /// before it. Acting on the focused control puts its tip away; any key
    /// but a navigation one ends the time in which focus is a key's doing.
    fn key(&mut self, event: &Event, now: Instant) -> bool {
        use cosmic::iced::keyboard::{Event as Keyboard, Key, key::Named};
        let before = self.tip;
        match event {
            _ if moves_focus(event) => {
                self.key_at = Some(now);
            }
            Event::Keyboard(Keyboard::KeyPressed { key, .. }) => {
                self.key_at = None;
                let modifier = matches!(
                    key,
                    Key::Named(
                        Named::Shift
                            | Named::Control
                            | Named::Alt
                            | Named::AltGraph
                            | Named::Super
                            | Named::Meta
                            | Named::Hyper
                            | Named::Fn
                            | Named::CapsLock
                            | Named::NumLock
                    )
                );
                if !modifier && matches!(self.tip, FocusTip::Since(_)) {
                    self.tip = FocusTip::Dismissed;
                }
            }
            _ => {}
        }
        self.tip != before
    }

    /// The pointer takes over from the keyboard when it moves or presses.
    /// Returns whether the tip changed.
    fn pointer(&mut self, event: &Event) -> bool {
        if !matches!(self.tip, FocusTip::Since(_)) {
            return false;
        }
        let takes_over = match event {
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. }) => true,
            Event::Mouse(mouse::Event::CursorMoved { position }) => match self.pointer {
                Some(from) => from.distance(*position) > POINTER_TAKEOVER,
                None => {
                    self.pointer = Some(*position);
                    false
                }
            },
            _ => false,
        };
        if takes_over {
            self.tip = FocusTip::Dismissed;
        }
        takes_over
    }

    /// A tip the pointer opened after this one takes its place: this one
    /// stays away until focus leaves the control.
    fn step_aside(&mut self) {
        if matches!(self.tip, FocusTip::Since(_)) {
            self.tip = FocusTip::Dismissed;
        }
    }

    /// The window regained focus: a following tip waits its delay again,
    /// as one the pointer opened does.
    fn window_focused(&mut self, now: Instant) {
        if let FocusTip::Since(since) = &mut self.tip {
            *since = now;
        }
    }

    /// When the tip opens, while it follows focus.
    fn opens_at(&self) -> Option<Instant> {
        match self.tip {
            FocusTip::Since(since) => Some(since + FOCUS_TIP_DELAY),
            _ => None,
        }
    }
}

struct State {
    hover: Animation<bool>,
    tooltip: Animation<bool>,
    entered: Option<Instant>,
    tip_open: bool,
    /// Where the pointer rested on the control when its tooltip opened,
    /// from the control's top-left corner.
    tip_pointer: Option<Vector>,
    /// Set by a press on the control; its tooltip stays hidden until the
    /// pointer really leaves.
    tip_suppressed: Option<PressSuppression>,
    /// Keyboard focus on the control, and the tip that follows it.
    focus: FocusTracker,
    /// Whether focus belongs to this tip or one inside it, open or on its way.
    follows_focus: bool,
    /// The tips opened when this one last opened: see [`TIPS_OPENED`].
    tips_seen: TipsOpened,
    /// Where the pointer rested when this tip stepped aside for one that
    /// keyboard focus opened. It stays away until the pointer moves on.
    tip_yielded: Option<Point>,
    inspect_control: bool,
    /// Whether `disabled` is yet to be read for a tip that focus opens: the
    /// control changes only when the view is rebuilt.
    inspect_focus: bool,
    disabled: bool,
    focused: bool,
    now: Instant,
    faded: RefCell<Option<FadedTheme>>,
    /// What a [`Kind::Dialog`] is to a screen reader.
    dialog: OnceCell<Box<DialogNode>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hover: Animation::new(false).duration(HOVER_DURATION),
            tooltip: Animation::new(false).duration(HOVER_DURATION),
            entered: None,
            tip_open: false,
            tip_pointer: None,
            tip_suppressed: None,
            focus: FocusTracker::default(),
            follows_focus: false,
            tips_seen: TipsOpened::default(),
            tip_yielded: None,
            inspect_control: true,
            inspect_focus: true,
            disabled: false,
            focused: true,
            now: Instant::now(),
            faded: RefCell::new(None),
            dialog: OnceCell::new(),
        }
    }
}

/// What the tooltips inside another one's control answer to now.
#[derive(Default)]
struct NestedTips {
    /// The pointer is on a control with a tip of its own.
    pointed: bool,
    /// The keyboard is on one.
    focused: bool,
}

impl NestedTips {
    /// Reads them from `tree`, whose widgets have already had the event.
    fn find(&mut self, tree: &Tree) {
        if tree.tag == tree::Tag::of::<TooltipTag>() {
            let state = tree.state.downcast_ref::<State>();
            self.pointed |= state.hover.value();
            self.focused |= state.follows_focus;
        }
        for child in &tree.children {
            self.find(child);
        }
    }
}

impl<Message> Effect<'_, Message> {
    /// Whether a control inside has keyboard focus.
    fn child_focused(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let mut focus = ChildFocus::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut focus);
        focus.0
    }

    /// The focused control inside, if there is one.
    fn focused_inside(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<FocusedControl> {
        let mut found = focus_report::FindFocused::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut found);
        found.0
    }

    /// Notes the control `event`, no pointer's, presses for
    /// [`key_pressed_control`]. [`Self::press_with_space`] notes a Space's,
    /// which presses nothing in a field that types it.
    fn note_key_pressed_control(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) {
        use cosmic::iced::keyboard::{self, Key, key::Named};
        let control = match event {
            Event::A11y(id, request)
                if request.action == iced_accessibility::accesskit::Action::Click =>
            {
                Some(id.clone())
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter),
                ..
            }) => {
                let focused = self.focused_inside(tree, layout, renderer);
                // The window notes the press before a surface drawn inside
                // it, which knows better only while the keyboard is there.
                if focused.is_none() && matches!(self.kind, Kind::NotesInput { .. }) {
                    return;
                }
                focused.and_then(FocusedControl::into_id)
            }
            _ => None,
        };
        KEY_PRESSED_CONTROL.set(control);
    }

    /// Presses the focused control inside with a Space that nothing took, by
    /// sending it the Enter it answers. A held Space presses once. One that
    /// does nothing on Enter leaves the Space for whatever else answers it.
    fn press_with_space(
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
        if shell.is_event_captured() || is_held_activation(event) {
            return;
        }
        let Some(enter) = space_as_enter(event) else {
            return;
        };
        let Some(focused) = self.focused_inside(tree, layout, renderer) else {
            return;
        };
        KEY_PRESSED_CONTROL.set(focused.into_id());
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            &enter,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if shell.is_event_captured() {
            note_space_press();
        }
    }

    /// Where the focused control inside is, if Tab stops on it.
    fn focused_stop(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
    ) -> Option<Rectangle> {
        let mut focus = FocusedStop::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut focus);
        focus.0
    }
}

impl<'a, Message: 'a> Effect<'a, Message> {
    /// Tells the host this tooltip is in that its tip is open: see
    /// [`tip_host`].
    fn claim_surface_tip(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let Some(tip) = self.tip.as_mut() else {
            return;
        };
        if !tip.says_anything() {
            return;
        }
        // A scrollable lays its content out where it would be unscrolled,
        // and surfaces are placed in the window's coordinates.
        let bounds = layout.bounds() - layout.virtual_offset();
        let pointer = tree.state.downcast_ref::<State>().tip_pointer;
        let (anchor, side) = match tip.placement {
            // Above the window's native child surfaces, a tip kept above
            // them opens below its control as any other does.
            TipPlacement::Below | TipPlacement::Above => (bounds, TipSide::Below),
            TipPlacement::Beside { rest } => {
                let level = pointer.map_or(bounds.center_y(), |pointer| bounds.y + pointer.y);
                (
                    Rectangle::new(
                        Point::new(bounds.x, level),
                        Size::new(bounds.width + rest, 0.0),
                    ),
                    TipSide::Leading,
                )
            }
        };
        if tip.source.refresh() {
            tip.content = None;
        }
        let Tip {
            source, content, ..
        } = tip;
        let source: &TipSource<'a> = source;
        let label = source.body();
        surface_tip::claim(anchor, side, label, || {
            let created = content.is_none();
            let content = content.get_or_insert_with(|| match source {
                TipSource::Static(label) => tip_content(label),
                TipSource::Dynamic { built, .. } => {
                    tip_content(&built.as_ref().expect("dynamic tip refreshed").1)
                }
            });
            if tree.children.len() < 2 {
                tree.children.push(Tree::new(&*content));
            } else if created {
                tree.children[1].diff(&mut *content);
            }
            content
                .as_widget_mut()
                .layout(
                    &mut tree.children[1],
                    renderer,
                    &layout::Limits::new(Size::ZERO, Size::INFINITE),
                )
                .size()
        });
    }
}

impl<'a, Message: 'a> Widget<Message, Theme, Renderer> for Effect<'a, Message> {
    fn tag(&self) -> tree::Tag {
        match self.kind {
            Kind::A11yTarget => tree::Tag::of::<A11yTargetTag>(),
            Kind::KeyboardList(_) => tree::Tag::of::<KeyboardListTag>(),
            Kind::FocusedKey(_) => tree::Tag::of::<FocusedKeyTag>(),
            Kind::UnclaimedKey(_) => tree::Tag::of::<UnclaimedKeyTag>(),
            Kind::KeyOutOfView { .. } => tree::Tag::of::<KeyOutOfViewTag>(),
            Kind::ListRow | Kind::ListEntry => tree::Tag::of::<ListRowTag>(),
            Kind::Passing(_) => tree::Tag::of::<PassingTag>(),
            Kind::Marked(_) => tree::Tag::of::<MarkedTag>(),
            Kind::RowContent(_) => tree::Tag::of::<RowContentTag>(),
            Kind::TabHistory(_) => tree::Tag::of::<TabHistoryTag>(),
            Kind::Hover => tree::Tag::of::<HoverTag>(),
            Kind::Fade(_) => tree::Tag::of::<FadeTag>(),
            Kind::Tooltip => tree::Tag::of::<TooltipTag>(),
            Kind::DriveAnimation(_) => tree::Tag::of::<AnimationDriverTag>(),
            Kind::Opaque => tree::Tag::of::<OpaqueTag>(),
            Kind::Pressed { .. } => tree::Tag::of::<PressedTag>(),
            Kind::DescribeControls(_) => tree::Tag::of::<DescribeControlsTag>(),
            Kind::Expanded(_) => tree::Tag::of::<ExpandedTag>(),
            Kind::KeyboardModal => tree::Tag::of::<KeyboardModalTag>(),
            Kind::Dialog => tree::Tag::of::<DialogTag>(),
            Kind::FocusScope { .. } => tree::Tag::of::<FocusScopeTag>(),
            Kind::SpacePresses => tree::Tag::of::<SpacePressesTag>(),
            Kind::PressesOnce => tree::Tag::of::<PressesOnceTag>(),
            Kind::ContextMenu => tree::Tag::of::<ContextMenuTag>(),
            Kind::RevealWidth { .. } => tree::Tag::of::<RevealWidthTag>(),
            Kind::NotesInput { .. } | Kind::WindowInput { .. } => tree::Tag::of::<NotesInputTag>(),
            Kind::WindowKey => tree::Tag::of::<WindowKeyTag>(),
        }
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        let identity = control_identity(&tree.children[0]).cloned();
        // An open tip's state sits after the content's and is rebuilt by
        // `overlay`; a new view starts from the content alone.
        tree.diff_children(std::slice::from_mut(&mut self.content));
        let changed_control = identity.as_ref() != control_identity(&tree.children[0]);
        let state = tree.state.downcast_mut::<State>();
        state.inspect_control = true;
        state.inspect_focus = true;
        if changed_control {
            *state = State::default();
        }
    }
    fn size(&self) -> Size<Length> {
        let mut size = self.content.as_widget().size();
        if let Kind::RevealWidth {
            width, progress, ..
        } = self.kind
        {
            size.width = Length::Fixed(width * progress);
        }
        size
    }
    fn size_hint(&self) -> Size<Length> {
        if matches!(self.kind, Kind::RevealWidth { .. }) {
            self.size()
        } else {
            self.content.as_widget().size_hint()
        }
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        if let Kind::RevealWidth {
            width,
            progress,
            leading,
        } = self.kind
        {
            let visible = (width * progress).min(limits.max().width);
            let child = self.content.as_widget_mut().layout(
                &mut tree.children[0],
                renderer,
                &layout::Limits::new(Size::new(width, 0.0), Size::new(width, limits.max().height)),
            );
            let height = child.size().height;
            let x = if leading { 0.0 } else { visible - width };
            return layout::Node::with_children(
                Size::new(visible, height),
                vec![child.move_to(Point::new(x, 0.0))],
            );
        }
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
        if matches!(self.kind, Kind::ListRow | Kind::ListEntry) {
            operation.custom(
                None,
                layout.bounds() - layout.virtual_offset(),
                &mut ListRowMarker {
                    entry: matches!(self.kind, Kind::ListEntry),
                },
            );
        }
        if let Kind::Passing(passing) = &mut self.kind {
            operation.custom(None, layout.bounds(), passing);
        }
        if let Kind::Marked(mut mark) = self.kind {
            operation.custom(None, layout.bounds(), &mut mark);
        }
        if matches!(self.kind, Kind::Tooltip) {
            operation.custom(
                None,
                layout.bounds() - layout.virtual_offset(),
                tree.state.downcast_mut::<State>(),
            );
        }
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            effect_layout(&self.kind, layout),
            renderer,
            operation,
        );
        // The button reports itself next, after the controls inside it.
        if let Kind::RowContent(mut mark) = self.kind {
            operation.custom(
                None,
                layout.bounds() - layout.virtual_offset(),
                &mut ListRowMarker { entry: false },
            );
            operation.custom(None, layout.bounds(), &mut mark);
        }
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
        if matches!(
            self.kind,
            Kind::NotesInput { .. } | Kind::WindowInput { .. } | Kind::Dialog
        ) {
            note_answer_key(event);
        }
        if matches!(
            self.kind,
            Kind::NotesInput { .. } | Kind::WindowInput { .. }
        ) {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. }) => {
                    note_pointer_press()
                }
                // Focus follows the pointer into a pane.
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    POINTER_USED_LAST.set(true);
                    FOCUS_STEPPED_LAST.set(false);
                }
                // A reader back from another window starts afresh.
                Event::Window(window::Event::Unfocused) => {
                    TAB_START.set(None);
                    HELD_MODIFIERS.set(cosmic::iced::keyboard::Modifiers::empty());
                }
                Event::Keyboard(cosmic::iced::keyboard::Event::ModifiersChanged(modifiers)) => {
                    HELD_MODIFIERS.set(*modifiers);
                }
                // An assistive technology's action is no pointer's either:
                // its reader keeps their place as one on the keyboard does.
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { .. })
                | Event::A11y(..) => {
                    POINTER_PRESSED_LAST.set(false);
                    POINTER_USED_LAST.set(false);
                    if !is_modifier_press(event) {
                        FOCUS_STEPPED_LAST.set(tab_step(event).is_some());
                    }
                    if !is_modifier_press(event) && !is_answer(event) {
                        KEYBOARD_HANDED_ON.set(false);
                    }
                    if tab_step(event).is_none() && !is_modifier_press(event) {
                        TAB_START.set(None);
                    }
                    // An open popover sees a key first, and the window only
                    // one that no popover took.
                    if !shell.is_event_captured() {
                        KEY_POPOVER.set(match &self.kind {
                            Kind::NotesInput { popover } => popover.clone(),
                            _ => None,
                        });
                        if !is_modifier_press(event) {
                            self.note_key_pressed_control(tree, event, layout, renderer);
                        }
                    }
                }
                _ => {}
            }
            let follows_menu_key = follows_menu_key(event);
            if repeats_space_press(event) || follows_menu_key {
                shell.capture_event();
                return;
            }
        }
        // Held until the press has been passed on.
        let _press_under_way = if matches!(
            self.kind,
            Kind::NotesInput { .. } | Kind::WindowInput { .. }
        ) && !shell.is_event_captured()
        {
            let verdict = second_press::judge(event, cursor, layout.bounds(), |question| {
                second_press::asks(
                    &mut self.content,
                    &mut tree.children[0],
                    layout,
                    renderer,
                    question,
                )
            });
            match verdict {
                second_press::Verdict::Stray => {
                    shell.capture_event();
                    return;
                }
                second_press::Verdict::Pass(under_way) => under_way,
            }
        } else {
            None
        };
        if matches!(self.kind, Kind::A11yTarget)
            && let Event::A11y(id, request) = event
        {
            use iced_accessibility::{A11yId, accesskit::TreeId};
            if request.target_tree != TreeId::ROOT
                || request.target_node != A11yId::from(id.clone()).into()
            {
                return;
            }
        }
        if matches!(self.kind, Kind::WindowKey)
            && !shell.is_event_captured()
            && let Event::Keyboard(event) = event
            && let Some(message) = self
                .on_focused_key
                .as_ref()
                .and_then(|on_key| on_key(event))
        {
            shell.publish(message);
            shell.capture_event();
            return;
        }
        if let Kind::FocusedKey(control) = &self.kind
            && let Some(on_key) = &self.on_focused_key
            && let Event::Keyboard(event) = event
        {
            if shell.is_event_captured() {
                return;
            }
            // The key is asked about first: it is a match on one event,
            // where finding focus walks the content, and a list can wrap
            // every row this way while the reader types elsewhere.
            if let Some(message) = on_key(event) {
                let mut any = ChildFocus::default();
                let mut one = control.as_ref().map(|control| ControlFocus(control, false));
                let focus: &mut dyn Operation = match &mut one {
                    Some(one) => one,
                    None => &mut any,
                };
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    focus,
                );
                let focused = one.map_or(any.0, |one| one.1);
                let menu = focused
                    && crate::ui_controls::is_escape(event)
                    && any_raised(&mut self.content, &mut tree.children[0], layout, renderer);
                if focused && !menu {
                    shell.publish(message);
                    shell.capture_event();
                    return;
                }
            }
        }
        if matches!(self.kind, Kind::Dialog)
            && !shell.is_event_captured()
            && let Event::Keyboard(key) = event
            && crate::ui_controls::is_escape(key)
            && let Some(on_escape) = &self.on_focused_key
            && !any_raised(&mut self.content, &mut tree.children[0], layout, renderer)
        {
            // The window doesn't see a key its dialog took, and whoever closed
            // a dialog with one is on the keyboard.
            POINTER_PRESSED_LAST.set(false);
            if let Some(message) = on_escape(key) {
                shell.publish(message);
            }
            shell.capture_event();
            return;
        }
        if let Kind::KeyOutOfView { controls } = &self.kind
            && !shell.is_event_captured()
            && let Event::Keyboard(event) = event
            && let Some(message) = self
                .on_focused_key
                .as_ref()
                .and_then(|on_key| on_key(event))
            && out_of_view(
                &mut self.content,
                &mut tree.children[0],
                layout,
                renderer,
                viewport,
                controls,
            )
        {
            shell.publish(message);
            shell.capture_event();
            return;
        }
        if let Kind::KeyboardList(true) = self.kind
            && let Event::Keyboard(key) = event
            && let Some(step) = ListStep::pressed(key)
        {
            let mut focus = ListFocus::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut focus,
            );
            if let Some(current) = focus.focused
                && (!focus.focused_entry || step == ListStep::Next)
            {
                // A list that scrolls within the wrapper says how tall its
                // view is; around it, the scrollable's view is the viewport.
                let view = focus.view.unwrap_or(viewport.height);
                let target = step
                    .target(
                        Some(current),
                        focus.rows.len(),
                        Ends::Stop,
                        |_| true,
                        |from, to| list_step::show_at_once(focus.rows[from], focus.rows[to], view),
                    )
                    .unwrap_or(current);
                let mut movement = MoveListFocus {
                    target,
                    index: 0,
                    active: None,
                    keyed: (target != current).then(Instant::now),
                };
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut movement,
                );
                if reveal_focus::reveal_focused_in(
                    &mut self.content,
                    &mut tree.children[0],
                    layout,
                    renderer,
                ) {
                    shell.invalidate_layout();
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }
        // Modifier state is not a key press: widgets beneath keep their own
        // copy of it for the clicks and drags that follow, and would be left
        // believing a modifier is still held.
        if matches!(self.kind, Kind::KeyboardModal)
            && matches!(
                event,
                Event::Keyboard(
                    cosmic::iced::keyboard::Event::KeyPressed { .. }
                        | cosmic::iced::keyboard::Event::KeyReleased { .. }
                )
            )
        {
            shell.capture_event();
            return;
        }
        if let Kind::TabHistory(Some(navigation)) = self.kind
            && let Event::Keyboard(key_event) = event
            && let cosmic::iced::keyboard::Event::KeyPressed { key, modifiers, .. }
            | cosmic::iced::keyboard::Event::KeyReleased { key, modifiers, .. } = key_event
            && (crate::tab_history::is_chord(key, *modifiers)
                || navigation.into_iter().flatten().any(|binding| {
                    crate::workspace_widget::shortcut_press_matches(binding, key_event)
                }))
        {
            shell.capture_event();
            return;
        }
        // The Menu key, or Shift+F10, opens the menu of the control that has
        // keyboard focus, at that control, as a right click there would.
        if matches!(self.kind, Kind::ContextMenu)
            && !shell.is_event_captured()
            && let Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                key, modifiers, ..
            }) = event
            && is_menu_key(key, *modifiers)
        {
            let mut menu = KeyboardMenu::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut menu,
            );
            if menu.focus.0 {
                // The menu takes the keys that choose from it before the
                // window notes them, so what they choose is this control's.
                let control = self.focused_inside(tree, layout, renderer);
                KEY_PRESSED_CONTROL.set(control.and_then(FocusedControl::into_id));
                let at =
                    mouse::Cursor::Available(menu.at.unwrap_or_else(|| layout.bounds().center()));
                for click in [
                    mouse::Event::ButtonPressed(mouse::Button::Right),
                    mouse::Event::ButtonReleased(mouse::Button::Right),
                ] {
                    self.content.as_widget_mut().update(
                        &mut tree.children[0],
                        &Event::Mouse(click),
                        layout,
                        at,
                        renderer,
                        clipboard,
                        shell,
                        viewport,
                    );
                }
                shell.capture_event();
                shell.invalidate_layout();
                shell.request_redraw();
                return;
            }
        }
        if let Kind::RevealWidth { progress, .. } = self.kind {
            let clipped = layout.bounds().intersection(viewport).unwrap_or_default();
            let cursor = if progress < 1.0 || !cursor.is_over(clipped) {
                mouse::Cursor::Unavailable
            } else {
                cursor
            };
            if progress < 1.0 && !matches!(event, Event::Window(_)) {
                return;
            }
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                effect_layout(&self.kind, layout),
                cursor,
                renderer,
                clipboard,
                shell,
                &clipped,
            );
            return;
        }
        if matches!(self.kind, Kind::FocusScope { form: false }) && is_held_activation(event) {
            // A held Enter or Space would answer every question it meets,
            // including the next one a queue of closes opens.
            shell.capture_event();
            return;
        }
        if matches!(self.kind, Kind::PressesOnce)
            && (is_held_activation(event) || (is_activation(event) && answer_key_pressed_again()))
            && self.focused_inside(tree, layout, renderer).is_some()
        {
            shell.capture_event();
            return;
        }
        // Where focus was before a key acts on it: focus a click or a task
        // gave the control is not the key's doing, and a key acting on the
        // focused control puts its tip away.
        let mut focus_changed = false;
        if matches!(self.kind, Kind::Tooltip) && matches!(event, Event::Keyboard(_)) {
            let now = Instant::now();
            let focused = tree
                .state
                .downcast_ref::<State>()
                .focus
                .asks(event)
                .then(|| self.child_focused(tree, layout, renderer));
            let focus = &mut tree.state.downcast_mut::<State>().focus;
            if let Some(focused) = focused {
                focus_changed |= focus.observe(focused, now, cursor.position());
            }
            focus_changed |= focus.key(event, now);
            if focus.key_at == Some(now) {
                // Frames that find where the key moved focus: the next one,
                // and one later in case the key's task finishes after it.
                shell.request_redraw();
                shell.request_redraw_at(now + FOCUS_SETTLE / 2);
            }
        }
        // Whether a control inside has the keyboard is asked before the key
        // reaches it: a field may let go of the keyboard on this very key.
        let mut inside = None;
        if matches!(self.kind, Kind::UnclaimedKey(Focus::Inside))
            && !shell.is_event_captured()
            && let Event::Keyboard(key) = event
        {
            inside = self
                .on_focused_key
                .as_ref()
                .and_then(|on_key| on_key(key))
                .filter(|_| self.child_focused(tree, layout, renderer));
        }
        if let Some(message) = inside {
            use cosmic::iced::keyboard;
            // An editor the keyboard has just left reports its dropped
            // selection on whatever event comes next, which is no answer to
            // this key. The modifiers, as the key has them, bring that out
            // first: they are only ever noted.
            if let Event::Keyboard(
                keyboard::Event::KeyPressed { modifiers, .. }
                | keyboard::Event::KeyReleased { modifiers, .. },
            ) = event
            {
                self.content.as_widget_mut().update(
                    &mut tree.children[0],
                    &Event::Keyboard(keyboard::Event::ModifiersChanged(*modifiers)),
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
            let mut published = Vec::new();
            let mut taken = Shell::new(&mut published);
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                &mut taken,
                viewport,
            );
            let silent = taken.is_empty();
            shell.merge(taken, |message| message);
            if !shell.is_event_captured() || (silent && !self.child_focused(tree, layout, renderer))
            {
                shell.publish(message);
                shell.capture_event();
            }
            return;
        }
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
        if matches!(self.kind, Kind::SpacePresses) {
            if !shell.is_event_captured()
                && let Some(enter) = space_as_enter(event)
            {
                let mut focus = ChildFocus::default();
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut focus,
                );
                if focus.0 {
                    // A held Space would press again with every repeat.
                    if !is_held_activation(event) {
                        note_space_press();
                        self.content.as_widget_mut().update(
                            &mut tree.children[0],
                            &enter,
                            layout,
                            cursor,
                            renderer,
                            clipboard,
                            shell,
                            viewport,
                        );
                    }
                    shell.capture_event();
                }
            }
            return;
        }
        if let Kind::FocusScope { form } = self.kind {
            if !shell.is_event_captured()
                && let Some(backwards) = scope_step(event).filter(|_| !form || is_tab(event))
            {
                let mut focus = ScopeFocus::default();
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut focus,
                );
                if focus.count > 0 {
                    let target = match (focus.focused, backwards) {
                        (Some(current), false) => (current + 1) % focus.count,
                        (Some(current), true) => (current + focus.count - 1) % focus.count,
                        (None, false) => 0,
                        (None, true) => focus.count - 1,
                    };
                    self.content.as_widget_mut().operate(
                        &mut tree.children[0],
                        layout,
                        renderer,
                        &mut FocusNth { target, index: 0 },
                    );
                    shell.request_redraw();
                }
                // Even with nothing to focus, the key stays in the dialog.
                shell.capture_event();
            } else if !form && !shell.is_event_captured() && is_typed_text(event) {
                // Text no control took was meant for whatever had the
                // keyboard before the question appeared. Whoever is still
                // typing hasn't read it, so the Enter that ends their line
                // must not answer it: focus leaves every choice until Tab
                // or a click picks one.
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut FocusNth {
                        target: usize::MAX,
                        index: 0,
                    },
                );
                shell.request_redraw();
                shell.capture_event();
            } else if !form
                && !shell.is_event_captured()
                && let Some(enter) = space_as_enter(event)
            {
                note_space_press();
                // Buttons here answer only Enter. Space, which every
                // toolkit also uses to press a focused button, reaches them
                // as Enter once no focused control has taken it for itself,
                // as a text field and a checkbox do.
                self.content.as_widget_mut().update(
                    &mut tree.children[0],
                    &enter,
                    layout,
                    cursor,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
                shell.capture_event();
            } else if form {
                self.press_with_space(
                    tree, event, layout, cursor, renderer, clipboard, shell, viewport,
                );
            }
            return;
        }
        // Text takes a press for itself, and the control that had the keyboard
        // never learns of it. A key pressed over the selection isn't for that
        // control any more.
        if matches!(self.kind, Kind::UnclaimedKey(Focus::Control))
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            )
        {
            let mut leave = LeaveStops {
                cursor,
                left: false,
            };
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut leave,
            );
            if leave.left {
                shell.request_redraw();
            }
        }
        if let Kind::UnclaimedKey(focus) = self.kind
            && !shell.is_event_captured()
            && let Event::Keyboard(event) = event
            && let Some(message) = self
                .on_focused_key
                .as_ref()
                .and_then(|on_key| on_key(event))
        {
            let answers = match focus {
                Focus::Anywhere => true,
                // Answered above, where it had the keyboard.
                Focus::Inside => false,
                Focus::Control => self.focused_stop(tree, layout, renderer).is_some(),
            };
            if answers {
                shell.publish(message);
                shell.capture_event();
                return;
            }
        }
        if matches!(
            self.kind,
            Kind::NotesInput { .. } | Kind::WindowInput { .. }
        ) {
            self.press_with_space(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
        }
        // A popover overlay sees Tab before the window. Leave the opener
        // available unless the overlay claims the key or already has focus.
        if matches!(self.kind, Kind::NotesInput { .. })
            && tab_step(event).is_some()
            && TAB_START.with(|start| start.borrow().is_some())
        {
            let mut focus = ChildFocus::default();
            if !shell.is_event_captured() {
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut focus,
                );
            }
            if shell.is_event_captured() || focus.0 {
                TAB_START.set(None);
            }
            return;
        }
        // Consume the opener even when local controls handle this Tab or
        // the window has handed traversal to another surface.
        if let Kind::WindowInput { keyboard_nav } = self.kind
            && let Some(backwards) = tab_step(event)
            && let Some(next) = TAB_START.take()
            && keyboard_nav
            && !shell.is_event_captured()
        {
            let (start, leads) = match next {
                NextTab::From(start) => (start, false),
                NextTab::To(start) => (start, true),
            };
            let mut stops = TabStart {
                start,
                stops: 0,
                focused: false,
                found: None,
            };
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut stops,
            );
            let target = if leads {
                stops.at_start().filter(|_| !backwards)
            } else {
                stops.target(backwards)
            };
            if let Some(target) = target {
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut FocusStop { target, index: 0 },
                );
                if reveal_focus::reveal_focused_in(
                    &mut self.content,
                    &mut tree.children[0],
                    layout,
                    renderer,
                ) {
                    shell.invalidate_layout();
                }
                if let Event::Keyboard(key) = event
                    && let Some(message) = self.on_focused_key.as_ref().and_then(|step| step(key))
                {
                    shell.publish(message);
                }
                shell.request_redraw();
                shell.capture_event();
            }
            return;
        }
        if matches!(
            self.kind,
            Kind::TabHistory(_)
                | Kind::A11yTarget
                | Kind::NotesInput { .. }
                | Kind::WindowInput { .. }
                | Kind::WindowKey
        ) {
            return;
        }
        if matches!(self.kind, Kind::ContextMenu) {
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right))
            ) && cursor.is_over(layout.bounds())
            {
                shell.invalidate_layout();
                shell.request_redraw();
            }
            return;
        }
        if matches!(self.kind, Kind::Opaque) {
            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
            ) && cursor.is_over(layout.bounds())
            {
                shell.capture_event();
            }
            return;
        }
        if let Kind::DriveAnimation(active) = self.kind {
            if active {
                shell.request_redraw();
            }
            return;
        }
        if matches!(self.kind, Kind::Fade(_)) {
            return;
        }
        // A navigation key moves focus through the task its message starts,
        // which runs after the key's events: a press and release delivered
        // together both come before it. So frames shortly after the key ask
        // where focus went; a key itself asked before it acted.
        let focused = (matches!(self.kind, Kind::Tooltip)
            && !matches!(event, Event::Keyboard(_))
            && tree.state.downcast_ref::<State>().focus.asks(event))
        .then(|| self.child_focused(tree, layout, renderer));
        let state = tree.state.downcast_mut::<State>();
        let now = match event {
            Event::Window(window::Event::RedrawRequested(at)) => *at,
            _ => Instant::now(),
        };
        state.now = now;
        match event {
            Event::Window(window::Event::Focused) => state.focused = true,
            Event::Window(window::Event::Unfocused) => state.focused = false,
            _ => {}
        }
        if matches!(self.kind, Kind::Tooltip) {
            if let Some(focused) = focused {
                focus_changed |= state.focus.observe(focused, now, cursor.position());
            }
            if matches!(event, Event::Window(window::Event::Focused)) {
                state.focus.window_focused(now);
            }
            focus_changed |= state.focus.pointer(event);
            if focus_changed {
                shell.request_redraw();
            }
        }
        let mut inside = state.focused
            && !matches!(event, Event::Mouse(mouse::Event::CursorLeft))
            && layout
                .bounds()
                .intersection(viewport)
                .is_some_and(|bounds| cursor.is_over(bounds));
        if !inside {
            state.inspect_control = true;
        }
        // A press keeps the tooltip hidden until the pointer leaves the
        // control or the window, or the window loses focus. An unavailable
        // cursor alone is not a leave: a menu the press opened hides the
        // pointer from this layer without it moving.
        let window_left = matches!(
            event,
            Event::Mouse(mouse::Event::CursorLeft) | Event::Window(window::Event::Unfocused)
        );
        let bounds = layout.bounds().intersection(viewport);
        if let Some(suppression) = &mut state.tip_suppressed
            && (window_left || suppression.released_by(cursor, bounds))
        {
            state.tip_suppressed = None;
        }
        let explains_disabled = self.tip.as_ref().is_some_and(|tip| tip.explains_disabled);
        // A [`tipless_tooltip`] keeps a tooltip's place with nothing to
        // show, so it never opens, to the pointer or to focus.
        let has_tip = self.tip.is_some();
        if matches!(self.kind, Kind::Tooltip)
            && has_tip
            && !explains_disabled
            && ((inside && state.inspect_control)
                || (state.inspect_focus && state.focus.opens_at().is_some()))
        {
            // The Widget API has no enabled query. COSMIC buttons expose this
            // through their root a11y node. Inspect on entry/rebuild, not every
            // animation frame; noninteractive explanatory tooltips still work.
            // Focus aimed at a disabled control by id still lands on it, and
            // a focused control that becomes disabled keeps focus.
            let nodes = self
                .content
                .as_widget()
                .a11y_nodes(layout, &tree.children[0], cursor);
            state.disabled = nodes.root().len() == 1 && nodes.root()[0].node().is_disabled();
            state.inspect_control = false;
            state.inspect_focus = false;
        }
        inside &= explains_disabled || !state.disabled;
        inside &= has_tip || !matches!(self.kind, Kind::Tooltip);
        // A press acts, so the tip steps aside. A press on a control that is
        // unavailable does nothing, and is when its reason is most wanted.
        if matches!(self.kind, Kind::Tooltip)
            && inside
            && !explains_disabled
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
            )
        {
            state.tip_suppressed = Some(PressSuppression {
                at: cursor.position(),
                obscured: false,
            });
            state.entered = None;
            state.tip_open = false;
            state.tooltip = Animation::new(false).duration(HOVER_DURATION);
            shell.invalidate_layout();
            shell.request_redraw();
        }

        // A tip inside this one says more about what is under the pointer, or
        // about the control with the keyboard, so this one leaves it the
        // place. A press above still puts both away.
        let mut within = NestedTips::default();
        if matches!(self.kind, Kind::Tooltip) && (inside || state.focus.opens_at().is_some()) {
            within.find(&tree.children[0]);
            inside &= !within.pointed;
        }

        if state.hover.value() != inside {
            state.hover.go_mut(inside, now);
            state.entered = inside.then_some(now);
            shell.request_redraw();
        }
        match self.kind {
            Kind::Hover if state.hover.is_animating(now) => shell.request_redraw(),
            Kind::Tooltip => {
                // A tip that stepped aside for one focus opened comes back
                // once the pointer moves on, as the pointer takes over. It
                // comes back at once, deliberately: the reader already waited
                // its delay, and moving the pointer asks for it again.
                if let Some(rested) = state.tip_yielded
                    && (!inside
                        || cursor
                            .position()
                            .is_some_and(|at| at.distance(rested) > POINTER_TAKEOVER))
                {
                    state.tip_yielded = None;
                }
                let mut pointed = false;
                if let Some(entered) = state.entered.filter(|_| {
                    inside && state.tip_suppressed.is_none() && state.tip_yielded.is_none()
                }) {
                    let deadline = entered + TOOLTIP_DELAY;
                    pointed = now >= deadline;
                    if !pointed {
                        shell.request_redraw_at(deadline);
                    }
                }
                // A disabled control's tip opens only to say why it is
                // disabled, whatever brought focus there. A tip whose
                // control scrolled out of view waits until it is back.
                let mut focused = false;
                let follows = state.focus.opens_at().filter(|_| {
                    state.focused
                        && has_tip
                        && !within.focused
                        && layout.bounds().intersects(viewport)
                        && (explains_disabled || !state.disabled)
                });
                state.follows_focus = follows.is_some() || within.focused;
                if let Some(deadline) = follows {
                    focused = now >= deadline;
                    if !focused {
                        shell.request_redraw_at(deadline);
                    }
                }
                // One tip at a time: a tip opened the other way since this
                // one opened takes its place.
                if state.tooltip.value() {
                    let opened = TIPS_OPENED.get();
                    if pointed && !focused && opened.focus != state.tips_seen.focus {
                        state.tip_yielded = cursor.position();
                        pointed = false;
                    } else if focused && !pointed && opened.pointer != state.tips_seen.pointer {
                        state.focus.step_aside();
                        focused = false;
                    }
                }
                let visible = pointed || focused;
                if state.tooltip.value() != visible {
                    state.tooltip.go_mut(visible, now);
                    if visible {
                        let mut opened = TIPS_OPENED.get();
                        if pointed {
                            opened.pointer += 1;
                        } else {
                            opened.focus += 1;
                        }
                        TIPS_OPENED.set(opened);
                        state.tips_seen = opened;
                    }
                    if visible && !state.tip_open {
                        state.tip_open = true;
                        // A retained row can outlive the time its tip described.
                        // Cache dynamic wording only for this opening.
                        if let Some(Tip {
                            source: TipSource::Dynamic { built, .. },
                            content,
                            ..
                        }) = &mut self.tip
                        {
                            *built = None;
                            *content = None;
                        }
                        // A tip focus opened sits beside the control, not
                        // wherever the pointer happens to be.
                        state.tip_pointer = cursor
                            .position_in(layout.bounds())
                            .filter(|_| pointed)
                            .map(|point| Vector::new(point.x, point.y));
                        shell.invalidate_layout();
                    }
                    shell.request_redraw();
                }
                // A hosted tip's surface fades it in itself, and goes as
                // the tip starts to fade out.
                let hosted = surface_tip::hosted();
                if state.tooltip.is_animating(now) && !hosted {
                    shell.request_redraw();
                } else if !visible && state.tip_open {
                    state.tip_open = false;
                    shell.invalidate_layout();
                    shell.request_redraw();
                }
                if hosted && visible && state.tip_open {
                    self.claim_surface_tip(tree, layout, renderer);
                }
            }
            _ => {}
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
        if let Kind::RevealWidth { progress, .. } = self.kind
            && (progress < 1.0 || !cursor.is_over(layout.bounds()))
        {
            return mouse::Interaction::None;
        }
        let interaction = self.content.as_widget().mouse_interaction(
            &tree.children[0],
            effect_layout(&self.kind, layout),
            cursor,
            viewport,
            renderer,
        );
        if matches!(self.kind, Kind::Opaque)
            && interaction == mouse::Interaction::None
            && cursor.is_over(layout.bounds())
        {
            mouse::Interaction::Idle
        } else {
            interaction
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
        if matches!(self.kind, Kind::RevealWidth { .. }) {
            if let Some(clipped) = layout.bounds().intersection(viewport) {
                renderer.with_layer(clipped, |renderer| {
                    self.content.as_widget().draw(
                        &tree.children[0],
                        renderer,
                        theme,
                        style,
                        effect_layout(&self.kind, layout),
                        cursor,
                        &clipped,
                    );
                });
            }
            return;
        }
        let state = tree.state.downcast_ref::<State>();
        if let Kind::Fade(progress) = self.kind {
            if progress <= 0.0 {
                return;
            }
            if progress < 1.0 {
                let mut cached = state.faded.borrow_mut();
                if cached.as_ref().is_none_or(|cached| cached.source != *theme) {
                    *cached = Some(FadedTheme::new(theme));
                }
                let faded = cached
                    .as_mut()
                    .expect("faded theme initialized")
                    .at(progress);
                let mut style = *style;
                style.text_color.a *= progress;
                style.icon_color.a *= progress;
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    faded,
                    &style,
                    layout,
                    cursor,
                    viewport,
                );
                return;
            }
        }
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        if let Kind::Hover = self.kind {
            // The shell's hover step, so a hovered group never reads as a
            // selected one.
            let alpha = state
                .hover
                .interpolate(0.0, crate::design::pointed_tint(theme), state.now);
            if alpha > 0.0
                && let Some(bounds) = layout.bounds().intersection(viewport)
            {
                let mut color: Color = theme.current_container().on.into();
                color.a *= alpha;
                // Draw after the child, otherwise opaque button surfaces
                // completely cover the feedback. This captures no events.
                renderer.with_layer(bounds, |renderer| {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: layout.bounds(),
                            border: cosmic::iced::Border {
                                radius: crate::design::RADIUS_S.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                        color,
                    )
                });
            }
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
        if matches!(self.kind, Kind::RevealWidth { progress, .. } if progress < 1.0) {
            return None;
        }
        // A host's tips are shown on surfaces of their own.
        let tip_open = tree.state.downcast_ref::<State>().tip_open
            && !surface_tip::hosted()
            && self.tip.as_mut().is_some_and(Tip::has_words);
        if let Some(tip) = self.tip.as_mut().filter(|_| tip_open) {
            tip.ensure_initialized(&mut tree.children);
        }
        let (content_state, tip_state) = tree.children.split_at_mut(1);
        let child = self.content.as_widget_mut().overlay(
            &mut content_state[0],
            effect_layout(&self.kind, layout),
            renderer,
            viewport,
            translation,
        );
        let state = tree.state.downcast_ref::<State>();
        if tip_open && let Some(tip) = &mut self.tip {
            let tip = overlay::Element::new(Box::new(TipOverlay {
                tip,
                tree: &mut tip_state[0],
                anchor: layout.bounds() + translation,
                progress: state.tooltip.interpolate(0.0, 1.0, state.now),
                pointer: state.tip_pointer,
            }));
            return Some(if let Some(child) = child {
                overlay::Group::with_children(vec![child, tip]).overlay()
            } else {
                tip
            });
        }
        child
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let mut accessible = self.content.as_widget().a11y_nodes(
            effect_layout(&self.kind, layout),
            &tree.children[0],
            cursor,
        );
        if let Some(tip) = &self.tip {
            tip.describe(&mut accessible);
        }
        if matches!(self.kind, Kind::Pressed { .. } | Kind::Expanded(_)) {
            use iced_accessibility::accesskit::{Role, Toggled};
            let is_button =
                |node: &iced_accessibility::A11yNode| node.node().role() == Role::Button;
            let nodes = if accessible.root().iter().any(is_button) {
                accessible.root_mut()
            } else {
                accessible.children_mut()
            };
            if let Some(button) = nodes.iter_mut().find(|node| is_button(node)) {
                let button = button.node_mut();
                match self.kind {
                    Kind::Expanded(open) => button.set_expanded(open),
                    Kind::Pressed { pressed, radio } => {
                        if radio {
                            button.set_role(Role::RadioButton);
                        }
                        button.set_toggled(if pressed {
                            Toggled::True
                        } else {
                            Toggled::False
                        });
                    }
                    _ => {}
                }
            }
        }
        if let Kind::DescribeControls(Some(words)) = &self.kind {
            use iced_accessibility::accesskit::Action;
            let key = words
                .split_once(": ")
                .map_or(words.as_str(), |(key, _)| key);
            let describe = |node: &mut iced_accessibility::A11yNode| {
                let control = node.node();
                let takes_keys = [Action::Click, Action::Focus]
                    .into_iter()
                    .any(|action| control.supports_action(action));
                if !takes_keys || control.is_disabled() {
                    return;
                }
                // What it says of itself comes first. A description that names
                // the key says what that does from there, and libcosmic gives
                // its buttons an empty one.
                let described = match control.description() {
                    None | Some("") => words.clone(),
                    Some(said) if said.lines().any(|line| line.starts_with(key)) => return,
                    Some(said) => format!("{said}\n{words}"),
                };
                node.node_mut().set_description(described);
            };
            accessible.root_mut().iter_mut().for_each(describe);
            accessible.children_mut().iter_mut().for_each(describe);
        }
        if matches!(self.kind, Kind::Dialog) {
            use iced_accessibility::accesskit::{Live, Node, Rect, Role};
            let bounds = layout.bounds() - layout.virtual_offset();
            let mut node = Node::new(Role::Dialog);
            node.set_modal();
            node.set_bounds(Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            ));
            let title = first_words(&accessible);
            let shown = tree.state.downcast_ref::<State>().dialog.get_or_init(|| {
                Box::new(DialogNode {
                    id: Id::unique(),
                    opened_as: title.map(str::to_owned),
                    renamed: Cell::new(false),
                })
            });
            if let Some(title) = title {
                node.set_label(title);
            }
            if title != shown.opened_as.as_deref() {
                shown.renamed.set(true);
            }
            // As it opens, the keyboard coming in has its title said.
            if shown.renamed.get() {
                node.set_live(Live::Polite);
                // What is in a live node is live unless it says otherwise.
                for inside in accessible.root_mut() {
                    if inside.node().live().is_none() {
                        inside.node_mut().set_live(Live::Off);
                    }
                }
            }
            return iced_accessibility::A11yTree::node_with_child_tree(
                iced_accessibility::A11yNode::new(node, shown.id.clone()),
                accessible,
            );
        }
        accessible
    }
    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        if matches!(self.kind, Kind::RevealWidth { progress, .. } if progress < 1.0) {
            return;
        }
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            effect_layout(&self.kind, layout),
            renderer,
            destinations,
        );
    }
}

impl<'a, Message: 'a> From<Effect<'a, Message>> for Element<'a, Message> {
    fn from(effect: Effect<'a, Message>) -> Self {
        Self::new(effect)
    }
}

/// The first words shown in `content`, in reading order, besides what a button
/// says.
fn first_words(content: &iced_accessibility::A11yTree) -> Option<&str> {
    use iced_accessibility::accesskit::{NodeId, Role};
    let nodes: std::collections::HashMap<NodeId, _> = content
        .root()
        .iter()
        .chain(content.children())
        .map(|node| (NodeId::from(node.id().clone()), node.node()))
        .collect();
    let mut pending: Vec<NodeId> = content
        .root()
        .iter()
        .rev()
        .map(|node| NodeId::from(node.id().clone()))
        .collect();
    while let Some(id) = pending.pop() {
        let Some(node) = nodes.get(&id) else { continue };
        match node.role() {
            Role::Button => {}
            Role::Paragraph if node.label().is_some_and(|words| !words.trim().is_empty()) => {
                return node.label();
            }
            _ => pending.extend(node.children().iter().rev()),
        }
    }
    None
}

// Keep the wrapper anonymous: giving it its child's ID would register two
// incompatible states under one name in iced's named-widget reconciliation.
fn control_identity(tree: &Tree) -> Option<&Id> {
    tree.id
        .as_ref()
        .or_else(|| tree.children.first().and_then(control_identity))
}

struct TipOverlay<'a, 'b, Message> {
    tip: &'a mut Tip<'b, Message>,
    tree: &'a mut Tree,
    anchor: Rectangle,
    progress: f32,
    /// Where the pointer rested on the anchor, from its top-left corner.
    pointer: Option<Vector>,
}

impl<'b, Message: 'b> overlay::Overlay<Message, Theme, Renderer> for TipOverlay<'_, 'b, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        let placement = self.tip.placement;
        let content = self.tip.refresh_into(self.tree);
        let node = content.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, bounds),
        );
        let size = node.size();
        let (x, y) = match placement {
            TipPlacement::Beside { rest } => {
                let leading = self.anchor.x - size.width - TIP_GAP;
                let x = if leading >= 0.0 {
                    leading
                } else {
                    self.anchor.x + self.anchor.width + rest + TIP_GAP
                };
                let level = self
                    .pointer
                    .map_or(self.anchor.center_y(), |pointer| self.anchor.y + pointer.y);
                (x, level - size.height / 2.0)
            }
            placement => {
                let x = self.anchor.center_x() - size.width / 2.0;
                let below = self.anchor.y + self.anchor.height + TIP_GAP;
                let y = if placement == TipPlacement::Below && below + size.height <= bounds.height
                {
                    below
                } else {
                    self.anchor.y - size.height - TIP_GAP
                };
                (x, y)
            }
        };
        node.move_to(Point::new(
            x.clamp(0.0, (bounds.width - size.width).max(0.0)),
            y.clamp(0.0, (bounds.height - size.height).max(0.0)),
        ))
    }
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        draw_tip(
            self.tip.content.as_ref().expect("open tip initialized"),
            self.tree,
            renderer,
            theme,
            style,
            layout,
            cursor,
            self.progress,
        );
    }
}

/// Draws a tip's `content`, laid out at `layout`, on its surface, faded in
/// to `progress`.
#[allow(clippy::too_many_arguments)]
fn draw_tip<Message>(
    content: &Element<'_, Message>,
    tree: &Tree,
    renderer: &mut Renderer,
    theme: &Theme,
    style: &renderer::Style,
    layout: Layout<'_>,
    cursor: mouse::Cursor,
    progress: f32,
) {
    if progress <= 0.0 {
        return;
    }
    // The same surface as every other floating element
    // (`design::elevated`), faded as two primitives rather than by
    // deriving and serializing an entire theme per frame.
    let component = &theme.current_container().component;
    let fade = |color: Color| Color {
        a: color.a * progress,
        ..color
    };
    let mut style = *style;
    style.text_color = fade(component.on.into());
    renderer.with_layer(layout.bounds(), |renderer| {
        renderer.fill_quad(
            renderer::Quad {
                bounds: layout.bounds(),
                border: cosmic::iced::Border {
                    color: fade(crate::design::elevated_border(theme)),
                    width: crate::design::BORDER_WIDTH,
                    radius: crate::design::RADIUS_S.into(),
                },
                ..Default::default()
            },
            fade(crate::design::floating_fill(theme)),
        );
        content.as_widget().draw(
            tree,
            renderer,
            theme,
            &style,
            layout,
            cursor,
            &layout.bounds(),
        );
    });
}

#[cfg(test)]
mod menu_typing_tests {
    use super::types;
    use cosmic::iced::{
        Event,
        keyboard::{self, Key, Location, Modifiers, key::Named},
    };

    #[test]
    fn open_menu_blocks_word_and_line_deletion_chords() {
        let press = |named: Named, modifiers: Modifiers| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(named),
                modified_key: Key::Named(named),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        };
        let word_mod = if cfg!(target_os = "macos") {
            Modifiers::ALT
        } else {
            Modifiers::CTRL
        };
        assert!(types(&press(Named::Backspace, Modifiers::empty())));
        assert!(types(&press(Named::Backspace, word_mod)));
        assert!(types(&press(Named::Delete, word_mod)));
        if cfg!(target_os = "macos") {
            assert!(types(&press(Named::Backspace, Modifiers::LOGO)));
            assert!(types(&press(Named::Delete, Modifiers::LOGO)));
        }
        // Unrelated navigation keys still pass through.
        assert!(!types(&press(Named::Tab, Modifiers::empty())));
    }
}

#[cfg(test)]
mod tests;
