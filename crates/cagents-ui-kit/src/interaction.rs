//! Shell effects and input layers that retain native accessibility trees.

use std::{borrow::Cow, cell::RefCell, sync::Arc, time::Duration};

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

mod composer_popover;
pub use composer_popover::composer_popover;
mod pair;
pub use pair::{footed, with_inspector};
mod hover_card;
pub use hover_card::{HoverCard, place_for_anchor};
pub mod hover_hold;
pub use hover_hold::hover_region;
mod context_menu;
mod keyed_list;
mod raised;
pub(crate) use raised::Raised;
pub(crate) use raised::closed_beneath_front;
pub use raised::dismissing_backdrop;
mod list_navigation;
pub use list_navigation::{
    ListScroll, ScrollYCell, UniformRows, report_scroll_when, reveal_list_selection,
    selection_offset, track_scroll_y, track_scroll_y_changes,
};
mod reveal_focus;
pub use reveal_focus::{focus_group, reveal_focus};
mod reveal_start;
pub use reveal_start::reveal_start;
mod keycap;
pub use keycap::{CHORD_GAP, KeyChord, chords_caps, key_caps, key_hints};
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

/// Let a focused field answer Escape before its native blur handler runs.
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
        kind: Kind::FocusedKey,
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

/// The text a key press types, or `None` for a chord with Ctrl, Alt or
/// Super, a control key, or a blank: Space presses the focused row.
pub fn typed_text(event: &cosmic::iced::keyboard::Event) -> Option<&str> {
    match event {
        cosmic::iced::keyboard::Event::KeyPressed {
            text: Some(text),
            modifiers,
            ..
        } if !(modifiers.control() || modifiers.alt() || modifiers.logo())
            && !text.chars().any(char::is_control)
            && !text.trim().is_empty() =>
        {
            Some(text)
        }
        _ => None,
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
        kind: Kind::UnclaimedKey,
        tip: None,
        on_focused_key: Some(Box::new(on_key)),
    }
    .into()
}

#[derive(Default)]
struct ChildFocus(bool);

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

/// Arrow navigation stays inside the list that owns native keyboard focus.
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

struct ListRowMarker {
    entry: bool,
}

#[derive(Default)]
struct ListFocus {
    rows: Vec<Rectangle>,
    focused: Option<usize>,
    active: Option<usize>,
    active_entry: bool,
    focused_entry: bool,
}

impl Operation for ListFocus {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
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
        }
    }
}

/// Keys that move focus between controls. A tooltip that follows focus
/// watches for them while it has none, to tell a key's focus from a click's.
pub(crate) fn moves_focus(key: &cosmic::iced::keyboard::Key) -> bool {
    use cosmic::iced::keyboard::{Key, key::Named};
    matches!(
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
    bounds: Rectangle,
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
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        let delta = if self.bounds.y < bounds.y {
            self.bounds.y - bounds.y
        } else if self.bounds.y + self.bounds.height > bounds.y + bounds.height {
            self.bounds.y + self.bounds.height - bounds.y - bounds.height
        } else {
            0.0
        };
        if delta != 0.0 {
            state.scroll_by(
                operation::scrollable::AbsoluteOffset { x: 0.0, y: delta },
                bounds,
                content,
            );
        }
    }
}

const HOVER_DURATION: Duration = Duration::from_millis(120);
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
        route: WheelRoute::Horizontal,
    })
}

/// Treat a vertical mouse wheel as horizontal motion, except over a nested
/// scrollable that moves vertically, which keeps it.
///
/// A row of vertically scrolling lanes inside a horizontal scrollable wants
/// both: the wheel scrolls the lane under the pointer, and over the headings
/// and gaps between lanes it moves the row sideways. A lane already at its
/// end keeps the wheel too, so the row never slides out from under a pointer
/// that is scrolling a lane; a sideways trackpad swipe still moves the row.
pub fn horizontal_wheel_around_vertical<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(WheelInput {
        content: content.into(),
        route: WheelRoute::AroundVertical,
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
        labels: false,
    })
}

/// As [`overflow_fade_x`], for a strip of bare labels with no surface of
/// their own, such as quiet tabs: where an edge cuts a label, what still
/// shows of it fades out with it, so the edge never leaves a readable tail of
/// letters, such as the "er 1" of a "Worker 1" scrolled past. A label is the
/// run of focusable controls laid edge to edge, as a tab and its own Stop
/// control are.
pub fn overflow_fade_x_labels<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Horizontal,
        fill: Box::new(crate::design::base),
        headers: false,
        labels: true,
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
        labels: false,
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
    Element::new(OverflowFade {
        content: content.into(),
        axis: Axis::Vertical,
        fill: Box::new(fill),
        headers: false,
        labels: false,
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
        labels: false,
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
        if mostly_vertical(x, y) { y } else { x }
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
/// Give the control its own accessible name/description as well. The dwell clock
/// follows the control, not its label, so live status text cannot postpone it.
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
    tooltip_positioned(content, label, TipPlacement::Beside)
}

/// A tooltip that says why its disabled control can't be used, such as
/// "Turn off regular expressions (.*) to preserve case".
///
/// [`tooltip`] names a control and hides on a disabled one, whose name is no
/// longer an offer. This one shows on a disabled control, so wrap a control
/// with it only while the control is disabled, and with [`tooltip`]
/// otherwise; give the control the reason as its accessible description too.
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

/// `content` in the tooltip wrapper a [`disabled_tooltip`] puts it in, with
/// no tip. A control that wraps itself in one only while disabled takes this
/// while it can be pressed, so its widget tree keeps one shape and the
/// keyboard stays on it when it greys out.
pub(crate) fn tipless_tooltip<'a, Message: 'a>(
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TipPlacement {
    /// Beneath it, or above it where there is no room beneath.
    Below,
    Above,
    /// At its leading side, level with the pointer.
    Beside,
}

fn tooltip_positioned<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl Into<TipBody<'a>>,
    placement: TipPlacement,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::Tooltip,
        tip: Some(Tip {
            source: TipSource::Static(label.into()),
            placement,
            explains_disabled: false,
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

thread_local! {
    /// Whether the last press a [`notes_input`] surface saw was the
    /// pointer's or a finger's rather than a key's.
    static POINTER_PRESSED_LAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The control the next Tab or Shift+Tab continues from while nothing
    /// holds keyboard focus: see [`continue_tab_from`].
    static TAB_START: RefCell<Option<Id>> = const { RefCell::new(None) };
}

/// `content`, noting whether the reader's last press there was a key or the
/// pointer, for [`pointer_pressed_last`], wherever in it the press lands.
/// The application notes every press in its window, and a popover's
/// surface, which may be drawn apart from it, the press that closes it, so
/// that only a reader on the keyboard is handed back to its opener.
pub fn notes_input<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Effect {
        content: content.into(),
        kind: Kind::NotesInput,
        tip: None,
        on_focused_key: None,
    }
    .into()
}

/// Notes input for the whole window. If the window owns Tab traversal and
/// nothing holds focus, an unclaimed Tab can continue from a closed
/// popover's opener.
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

/// Whether the last press a [`notes_input`] surface saw was the pointer's
/// or a finger's, rather than a key's.
pub fn pointer_pressed_last() -> bool {
    POINTER_PRESSED_LAST.get()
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
    TAB_START.set(Some(control));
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
}

/// Focuses the `target`th stop Tab visits.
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

/// Lets Space press whichever button inside `content` holds focus, as Enter
/// does, for a row of controls outside a [`focus_scope`], such as a toolbar
/// over content that keeps its own arrows. A held Space presses once, and
/// Space on a focused button that can't act presses nothing; neither is
/// typed elsewhere. A Space a focused text field typed is its own, and one
/// with nothing inside focused is left for the window.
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

/// Whether Tab within a scope stops on a control. Selectable text registers
/// as focusable without an id; it is for the pointer to copy from, not a stop
/// on the way between a dialog's choices. A disabled button is no stop either,
/// unless it holds focus, so Tab moves on from it.
fn is_scope_stop(id: Option<&Id>, state: &dyn operation::Focusable) -> bool {
    id.is_some() && (state.is_focus_stop() || state.is_focused())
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

/// A key held down long enough to repeat Enter or Space.
fn is_held_activation(event: &Event) -> bool {
    use cosmic::iced::keyboard::{self, key::Named};
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed { key, repeat: true, .. })
            if *key == keyboard::Key::Named(Named::Enter)
                || *key == keyboard::Key::Character(" ".into())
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
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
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
    route: WheelRoute,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelRoute {
    /// Every wheel moves the content sideways.
    Horizontal,
    /// A wheel moving mostly vertically stays as it is over a scrollable
    /// that moves vertically, even one already at its end; any other wheel
    /// moves the content sideways.
    AroundVertical,
}

/// The wheel gesture in progress, and whether it keeps its vertical motion.
///
/// iced's scrollable keeps a gesture on the scrollable it started on until
/// the pointer moves well after the last wheel, a button changes, or the
/// wheel rests; ending ours by the same rules keeps the two agreeing. A
/// gesture that moved the content sideways therefore goes on doing so when
/// that motion brings a lane under the pointer.
#[derive(Default)]
struct WheelGesture {
    current: Option<(bool, Instant)>,
    /// Shift asks iced's scrollables for sideways motion, so a wheel with it
    /// held never keeps its vertical motion.
    shift: bool,
}

impl WheelGesture {
    /// iced's scrollable: a pointer motion this soon after a wheel belongs
    /// to the gesture.
    const MOTION_GRACE: Duration = Duration::from_millis(100);
    /// iced's scrollable: a wheel at rest this long has ended its gesture.
    const REST: Duration = Duration::from_millis(1500);

    fn observe(&mut self, event: &Event) {
        let ended = match event {
            Event::Keyboard(cosmic::iced::keyboard::Event::ModifiersChanged(modifiers)) => {
                let changed = modifiers.shift() != self.shift;
                self.shift = modifiers.shift();
                changed
            }
            Event::Mouse(
                mouse::Event::ButtonPressed(_)
                | mouse::Event::ButtonReleased(_)
                | mouse::Event::CursorLeft,
            ) => true,
            Event::Mouse(mouse::Event::CursorMoved { .. }) => self
                .current
                .is_some_and(|(_, at)| at.elapsed() > Self::MOTION_GRACE),
            _ => false,
        };
        if ended {
            self.current = None;
        }
    }

    /// Whether this wheel keeps its vertical motion: as the gesture decided
    /// if one is in progress, otherwise as `decide` says. Only the first
    /// wheel of a gesture pays for deciding.
    fn keeps_vertical(&mut self, decide: impl FnOnce() -> bool) -> bool {
        let keep = match self.current {
            Some((keep, at)) if at.elapsed() <= Self::REST => keep,
            _ => !self.shift && decide(),
        };
        self.current = Some((keep, Instant::now()));
        keep
    }
}

/// Finds whether a scrollable taller than its bounds - one that moves
/// vertically - lies under a point given in the operated layout's
/// coordinates.
///
/// Only the content of a scrollable under the point is visited, so a
/// scrollable scrolled out of its parent's sight is never found, and the
/// search costs about one visit per scrollable on the way to the point
/// rather than one per widget: on a board, the lanes, not their cards.
struct VerticalScrollableAt {
    point: Point,
    /// Scrolled distance of the content being visited.
    offset: Vector,
    /// What the next traversal, a just visited scrollable's content, does.
    next: Enter,
    found: bool,
}

enum Enter {
    /// Not a scrollable's content: visited as it is.
    Plain,
    /// The content of a scrollable under the point, scrolled this far.
    Scrolled(Vector),
    /// The content of a scrollable away from the point.
    Skip,
}

impl VerticalScrollableAt {
    fn new(point: Point) -> Self {
        Self {
            point,
            offset: Vector::ZERO,
            next: Enter::Plain,
            found: false,
        }
    }
}

impl Operation for VerticalScrollableAt {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let outer = self.offset;
        match std::mem::replace(&mut self.next, Enter::Plain) {
            _ if self.found => return,
            Enter::Skip => return,
            Enter::Scrolled(translation) => self.offset = outer + translation,
            Enter::Plain => {}
        }
        operate(self);
        self.offset = outer;
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.next = Enter::Plain;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        if self.found {
            return;
        }
        if bounds.contains(self.point + self.offset) {
            self.found = content_bounds.height > bounds.height;
            self.next = Enter::Scrolled(translation);
        } else {
            self.next = Enter::Skip;
        }
    }
}

/// Whether a wheel moves more vertically than horizontally.
fn mostly_vertical(x: f32, y: f32) -> bool {
    y.abs() > x.abs()
}

impl<Message> Widget<Message, Theme, Renderer> for WheelInput<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<WheelGesture>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(WheelGesture::default())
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
        let gesture = tree.state.downcast_mut::<WheelGesture>();
        gesture.observe(event);
        let remapped;
        let event = match (event, cursor.position_over(layout.bounds())) {
            (Event::Mouse(mouse::Event::WheelScrolled { delta }), Some(point)) => {
                let keep = self.route == WheelRoute::AroundVertical
                    && gesture.keeps_vertical(|| {
                        let mut under = VerticalScrollableAt::new(point);
                        let (mouse::ScrollDelta::Lines { x, y }
                        | mouse::ScrollDelta::Pixels { x, y }) = *delta;
                        mostly_vertical(x, y) && {
                            self.content.as_widget_mut().operate(
                                &mut tree.children[0],
                                layout.with_virtual_offset(layout.virtual_offset()),
                                renderer,
                                &mut under,
                            );
                            under.found
                        }
                    });
                if keep {
                    event
                } else {
                    remapped = wheel_as_horizontal(*delta);
                    &remapped
                }
            }
            (other, _) => other,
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

/// How far each edge's fade reaches, given how far the content has scrolled
/// from its start and how much of it lies past the viewport's end.
///
/// The fade is as deep as the content still hidden beyond that edge, up to
/// [`OVERFLOW_FADE`], so it shrinks to nothing as the content's own end comes
/// into view rather than vanishing over whatever row last reached the edge.
fn overflow_fades(offset: f32, viewport: f32, content: f32) -> (f32, f32) {
    let fade = |hidden: f32| {
        if hidden > 0.5 {
            hidden.min(OVERFLOW_FADE)
        } else {
            0.0
        }
    };
    (fade(offset), fade(content - offset - viewport))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Axis {
    Horizontal,
    Vertical,
}

struct OverflowFade<'a, Message> {
    content: Element<'a, Message>,
    axis: Axis,
    fill: Box<dyn Fn(&Theme) -> Color + 'a>,
    /// Whether the content is a list whose headers pin to its leading edge.
    headers: bool,
    /// Whether the content is a strip of bare labels; see
    /// [`overflow_fade_x_labels`].
    labels: bool,
}

/// How far the fade reaches at the start and the end of the strip.
#[derive(Clone, Copy, Default, PartialEq)]
struct OverflowState {
    start: f32,
    end: f32,
    /// How far the start's edge lies from the nearest group of a list whose
    /// headers pin there, when it has any: none while one spans the edge.
    header_room: Option<f32>,
    /// How much of a label cut by each edge the fade covers in full before
    /// its ramp begins; see [`label_cuts`].
    start_solid: f32,
    end_solid: f32,
}

struct OverflowProbe {
    axis: Axis,
    state: OverflowState,
    found: bool,
    /// Whether to look inside the scrollable for [`PinnedHeaders`].
    headers: bool,
    /// The extents of the strip's focusable controls, in its content's
    /// coordinates, when it is a strip of bare labels.
    labels: Option<Vec<(f32, f32)>>,
    /// Where the strip's content starts, how far it is scrolled, and how wide
    /// its viewport is.
    strip: (f32, f32, f32),
    /// The strip's start, where the scrollable lays its content out.
    edge: f32,
    /// How far below the scrollable, or once inside the list below it, the
    /// walk has come.
    depth: usize,
    seek: Seek,
}

/// How far a probe has come through a list whose headers pin.
#[derive(Clone, Copy, PartialEq)]
enum Seek {
    Looking,
    /// The list was marked; its own children are its groups.
    Entering,
    /// Inside the list, looking for its groups.
    Groups,
    /// A group was marked; its own children are its rows.
    Group,
    Done,
}

impl OverflowProbe {
    fn new(axis: Axis, headers: bool, labels: bool) -> Self {
        Self {
            axis,
            state: OverflowState::default(),
            found: false,
            headers,
            labels: labels.then(Vec::new),
            strip: (0.0, 0.0, 0.0),
            edge: 0.0,
            depth: 0,
            seek: Seek::Looking,
        }
    }
}

impl<T> Operation<T> for OverflowProbe {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        // The strip is found near the root; every row beneath it would
        // otherwise be walked on each event and layout for nothing.
        if !self.found || self.labels.is_some() {
            operate(self);
            return;
        }
        if !self.headers {
            return;
        }
        let mut descend = |probe: &mut Self, limit: usize| {
            if probe.depth < limit {
                probe.depth += 1;
                operate(probe);
                probe.depth -= 1;
            }
        };
        match self.seek {
            Seek::Looking => descend(self, PINNED_LIST_DEPTH),
            Seek::Entering => {
                self.seek = Seek::Groups;
                let outside = std::mem::take(&mut self.depth);
                descend(self, PINNED_GROUP_DEPTH);
                self.depth = outside;
                self.seek = Seek::Done;
            }
            // A group's own rows say nothing more.
            Seek::Group => self.seek = Seek::Groups,
            Seek::Groups => descend(self, PINNED_GROUP_DEPTH),
            Seek::Done => {}
        }
    }

    fn focusable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _state: &mut dyn operation::Focusable,
    ) {
        if self.found
            && let Some(labels) = self.labels.as_mut()
        {
            let start = bounds.x - self.strip.0;
            labels.push((start, start + bounds.width));
        }
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if !self.found {
            return;
        }
        match (self.seek, state.downcast_ref::<PinnedHeaders>()) {
            (Seek::Looking, Some(PinnedHeaders::List)) => self.seek = Seek::Entering,
            (Seek::Groups, Some(PinnedHeaders::Group)) => {
                self.seek = Seek::Group;
                let (top, bottom) = (bounds.y - self.edge, bounds.y + bounds.height - self.edge);
                // Above the edge, the room is how far the group's end has
                // gone past it; below, how far its header is from reaching
                // it; spanning it, its header is pinned there.
                let room = if bottom <= 0.0 { -bottom } else { top.max(0.0) };
                self.state.header_room = Some(self.state.header_room.map_or(room, |r| r.min(room)));
            }
            _ => {}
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
        // The strip is the outermost scrollable. Nested ones (editor
        // panes, menus, code blocks) would otherwise overwrite the fade with
        // their offset.
        if self.found {
            return;
        }
        self.found = true;
        // The content is laid out from the viewport's start and drawn
        // shifted back by the scroll.
        self.edge = bounds.y + translation.y;
        self.strip = (content_bounds.x, translation.x, bounds.width);
        let (start, end) = match self.axis {
            Axis::Horizontal => overflow_fades(translation.x, bounds.width, content_bounds.width),
            Axis::Vertical => overflow_fades(translation.y, bounds.height, content_bounds.height),
        };
        self.state = OverflowState {
            start,
            end,
            ..OverflowState::default()
        };
    }
}

fn read_overflow<Message>(
    axis: Axis,
    (headers, labels): (bool, bool),
    content: &mut Element<'_, Message>,
    tree: &mut Tree,
    layout: Layout<'_>,
    renderer: &Renderer,
) -> OverflowState {
    let mut probe = OverflowProbe::new(axis, headers, labels);
    content
        .as_widget_mut()
        .operate(tree, layout, renderer, &mut probe);
    let mut state = probe.state;
    if let Some(mut labels) = probe.labels {
        let (_, offset, viewport) = probe.strip;
        (state.start_solid, state.end_solid) = label_cuts(&mut labels, offset, viewport);
    }
    state
}

/// The most of a cut label an overflow fade covers in full: about the width
/// of a short name. Past it, the rest of a long name shows on through the
/// fade's ramp, where it reads as a sentence cut off rather than as stray
/// letters.
const LABEL_CUT_HIDE: f32 = 3.0 * OVERFLOW_FADE;

/// How much of the label cut by each edge of a strip of bare labels the
/// fade covers in full, given each control's extent, how far the strip has
/// scrolled and how wide its viewport is. Controls laid edge to edge make one
/// label.
///
/// It is what still shows of the label, up to [`LABEL_CUT_HIDE`], and never
/// more than the label has lost past the edge, so the cover grows from
/// nothing as the edge starts to cut a label rather than blanking a whole
/// one the moment the strip moves.
fn label_cuts(controls: &mut [(f32, f32)], offset: f32, viewport: f32) -> (f32, f32) {
    controls.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut labels: Vec<(f32, f32)> = Vec::with_capacity(controls.len());
    for &(start, end) in controls.iter() {
        match labels.last_mut() {
            Some(label) if start <= label.1 + 0.5 => label.1 = label.1.max(end),
            _ => labels.push((start, end)),
        }
    }
    let cover = |shown: f32, lost: f32| shown.min(lost).clamp(0.0, LABEL_CUT_HIDE);
    let edge = offset + viewport;
    let cut = |at: f32| labels.iter().find(|(start, end)| *start < at && *end > at);
    (
        cut(offset).map_or(0.0, |(start, end)| cover(end - offset, offset - start)),
        cut(edge).map_or(0.0, |(start, end)| cover(edge - start, end - edge)),
    )
}

/// The pointer as the strip's content sees it: lifted off it where the fade
/// covers a cut label in full, which hides that label and so must not take
/// its hover or press either.
fn uncovered(state: &OverflowState, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Cursor {
    let covered = cursor.position_over(bounds).is_some_and(|point| {
        point.x < bounds.x + state.start_solid
            || point.x > bounds.x + bounds.width - state.end_solid
    });
    if covered { cursor.levitate() } else { cursor }
}

impl<Message> Widget<Message, Theme, Renderer> for OverflowFade<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<OverflowState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(OverflowState::default())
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
    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }
    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let overflow = read_overflow(
            self.axis,
            (self.headers, self.labels),
            &mut self.content,
            &mut tree.children[0],
            Layout::new(&node),
            renderer,
        );
        *tree.state.downcast_mut::<OverflowState>() = overflow;
        node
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
        let child_layout = layout.with_virtual_offset(layout.virtual_offset());
        // A wheel there still scrolls the strip, to bring the label back.
        let cursor = if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
            cursor
        } else {
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor)
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child_layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let overflow = read_overflow(
            self.axis,
            (self.headers, self.labels),
            &mut self.content,
            &mut tree.children[0],
            child_layout,
            renderer,
        );
        let state = tree.state.downcast_mut::<OverflowState>();
        if *state != overflow {
            *state = overflow;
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout.with_virtual_offset(layout.virtual_offset()),
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor),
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
            uncovered(tree.state.downcast_ref(), layout.bounds(), cursor),
            viewport,
        );
        let mut state = *tree.state.downcast_ref::<OverflowState>();
        if self.headers {
            // One statement rather than a nested `if`: without the test probe
            // below, Clippy would collapse the two and move the probe out.
            state.start = state
                .header_room
                .map_or(state.start, |room| state.start.min(room));
            #[cfg(test)]
            TOP_FADES.with(|fades| {
                if let Some(fades) = fades.borrow_mut().as_mut() {
                    fades.push(state.start);
                }
            });
        }
        if state.start <= 0.0 && state.end <= 0.0 {
            return;
        }
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        // The fill keeps its own alpha: on a translucent theme the fade
        // matches the composited surface instead of painting an opaque band.
        let color = (self.fill)(theme);
        renderer.with_layer(clip, |renderer| match self.axis {
            Axis::Horizontal => {
                if state.start > 0.0 {
                    let fade = Rectangle {
                        width: (state.start + state.start_solid).min(bounds.width),
                        ..bounds
                    };
                    fill_solid_overflow_fade(renderer, fade, Edge::Left, color, state.start_solid);
                }
                if state.end > 0.0 {
                    let width = (state.end + state.end_solid).min(bounds.width);
                    let fade = Rectangle {
                        x: bounds.x + bounds.width - width,
                        width,
                        ..bounds
                    };
                    fill_solid_overflow_fade(renderer, fade, Edge::Right, color, state.end_solid);
                }
            }
            Axis::Vertical => {
                // The scrollbar's rail keeps full strength: the thumb is the
                // position indicator, and every vertical scrollable keeps its
                // content out of the rail.
                let width = (bounds.width - crate::design::SCROLLBAR_GUTTER).max(0.0);
                if state.start > 0.0 {
                    let fade = Rectangle {
                        width,
                        height: state.start.min(bounds.height),
                        ..bounds
                    };
                    fill_overflow_fade(renderer, fade, Edge::Top, color);
                }
                if state.end > 0.0 {
                    let height = state.end.min(bounds.height);
                    let fade = Rectangle {
                        y: bounds.y + bounds.height - height,
                        width,
                        height,
                        ..bounds
                    };
                    fill_overflow_fade(renderer, fade, Edge::Bottom, color);
                }
            }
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

struct Inert<'a, Message> {
    content: Element<'a, Message>,
    clip_redraw: bool,
}

impl<Message> Widget<Message, Theme, Renderer> for Inert<'_, Message> {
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
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(_)) = event {
            let viewport = if self.clip_redraw {
                layout.bounds().intersection(viewport).unwrap_or_default()
            } else {
                *viewport
            };
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                shell,
                &viewport,
            );
        }
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            mouse::Cursor::Unavailable,
            viewport,
        );
    }
}

struct FadeOverflow<'a, Message> {
    content: Element<'a, Message>,
    background: Box<dyn Fn(&Theme) -> Color + 'a>,
}

impl<Message> Widget<Message, Theme, Renderer> for FadeOverflow<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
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
        let natural =
            layout::Limits::new(Size::ZERO, Size::new(f32::INFINITY, limits.max().height));
        let child = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, &natural);
        let size = limits.width(Length::Fill).height(Length::Shrink).resolve(
            Length::Fill,
            Length::Shrink,
            child.size(),
        );
        layout::Node::with_children(Size::new(size.width, child.size().height), vec![child])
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
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let Some(child) = layout.children().next() else {
            return;
        };
        renderer.with_layer(clip, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                child,
                cursor,
                &clip,
            );
        });
        if child.bounds().width > bounds.width + 0.5 {
            // A layer of its own: within one layer, quads are drawn beneath
            // text, so the fade would sit under the letters it should cover.
            let width = OVERFLOW_FADE.min(bounds.width);
            let fade = Rectangle {
                x: bounds.x + bounds.width - width,
                width,
                ..bounds
            };
            renderer.with_layer(clip, |renderer| {
                fill_overflow_fade(renderer, fade, Edge::Right, (self.background)(theme));
            });
        }
    }
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        layout
            .children()
            .next()
            .map_or_else(Default::default, |child| {
                self.content
                    .as_widget()
                    .a11y_nodes(child, &tree.children[0], cursor)
            })
    }
}

/// The edge of a scrolling surface that an overflow fade is opaque at.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// How far a fade's quad runs on past the edge it is opaque at.
///
/// iced's wgpu pipeline never snaps gradient quads to the pixel grid (its
/// vertex layout reads the snap flag from the quad's shadow colour), while
/// the layer clip and the scrollable's own clip are rounded out to whole
/// pixels. At a fractional scale the fade then stops half a pixel short of
/// the clip, and one column or row of content shows through it at half
/// strength: the light seam at the end of the tab strip. Running the quad on
/// past the edge, at full strength, and leaving the clip to cut it covers
/// that pixel at any scale.
const FADE_OVERDRAW: f32 = 1.0;

/// The quad that fills `fade` from clear to `color` at `edge`, run on past
/// that edge by [`FADE_OVERDRAW`], and where in it the colour is reached.
fn overflow_fade_quad(fade: Rectangle, edge: Edge) -> (Rectangle, Radians, f32) {
    use std::f32::consts::{FRAC_PI_2, PI};
    // iced treats 0 rad as upward (CSS 0deg); a gradient runs from its first
    // stop toward the angle, so it points at the opaque edge.
    let (quad, angle, depth) = match edge {
        Edge::Left => (
            Rectangle {
                x: fade.x - FADE_OVERDRAW,
                width: fade.width + FADE_OVERDRAW,
                ..fade
            },
            Radians(3.0 * FRAC_PI_2),
            fade.width,
        ),
        Edge::Right => (
            Rectangle {
                width: fade.width + FADE_OVERDRAW,
                ..fade
            },
            Radians(FRAC_PI_2),
            fade.width,
        ),
        Edge::Top => (
            Rectangle {
                y: fade.y - FADE_OVERDRAW,
                height: fade.height + FADE_OVERDRAW,
                ..fade
            },
            Radians(0.0),
            fade.height,
        ),
        Edge::Bottom => (
            Rectangle {
                height: fade.height + FADE_OVERDRAW,
                ..fade
            },
            Radians(PI),
            fade.height,
        ),
    };
    (quad, angle, depth / (depth + FADE_OVERDRAW))
}

fn fill_overflow_fade(renderer: &mut Renderer, fade: Rectangle, edge: Edge, color: Color) {
    fill_solid_overflow_fade(renderer, fade, edge, color, 0.0);
}

/// [`fill_overflow_fade`], at full strength over the last `solid` of `fade`
/// before its edge.
fn fill_solid_overflow_fade(
    renderer: &mut Renderer,
    fade: Rectangle,
    edge: Edge,
    color: Color,
    solid: f32,
) {
    let (bounds, angle, opaque) = overflow_fade_quad(fade, edge);
    let depth = match edge {
        Edge::Left | Edge::Right => fade.width,
        Edge::Top | Edge::Bottom => fade.height,
    };
    let opaque = if depth > 0.0 {
        opaque * ((depth - solid) / depth).clamp(0.0, 1.0)
    } else {
        opaque
    };
    renderer.fill_quad(
        renderer::Quad {
            bounds,
            border: Border::default(),
            shadow: Shadow::default(),
            snap: true,
        },
        Background::Gradient(Gradient::Linear(
            Linear::new(angle)
                .add_stop(0.0, Color { a: 0.0, ..color })
                .add_stop(opaque, color)
                .add_stop(1.0, color),
        )),
    );
}

#[derive(Clone, Copy)]
enum Kind {
    A11yTarget,
    KeyboardList(bool),
    FocusedKey,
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
    KeyboardModal,
    UnclaimedKey,
    /// Keeps focus among its controls; a `form` only for Tab: see
    /// [`form_focus_scope`].
    FocusScope {
        form: bool,
    },
    SpacePresses,
    NotesInput,
    WindowInput {
        keyboard_nav: bool,
    },
}

struct Effect<'a, Message> {
    content: Element<'a, Message>,
    kind: Kind,
    tip: Option<Tip<'a, Message>>,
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
}

struct Tip<'a, Message> {
    source: TipSource<'a>,
    placement: TipPlacement,
    /// Whether the label says why the control is disabled, so it shows while
    /// the control is; see [`disabled_tooltip`].
    explains_disabled: bool,
    /// The tip's surface, built when it first opens. A view names a tooltip
    /// for nearly every control and shows at most one of them, so the text,
    /// its container and their widget state are not built until then.
    content: Option<Element<'a, Message>>,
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
struct ListRowTag;
struct FadeTag;
struct TooltipTag;

#[cfg(test)]
pub(crate) fn has_tooltip(tree: &tree::Tree) -> bool {
    tree.tag == tree::Tag::of::<TooltipTag>() || tree.children.iter().any(has_tooltip)
}

struct AnimationDriverTag;
struct OpaqueTag;
struct PressedTag;
struct KeyboardModalTag;
struct FocusScopeTag;
struct SpacePressesTag;
struct ContextMenuTag;
struct RevealWidthTag;
struct NotesInputTag;

fn effect_layout(kind: Kind, layout: Layout<'_>) -> Layout<'_> {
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
                cosmic::iced::keyboard::Event::KeyPressed { key, .. }
                | cosmic::iced::keyboard::Event::KeyReleased { key, .. },
            ) => self.focused || moves_focus(key),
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
            Event::Keyboard(
                Keyboard::KeyPressed { key, .. } | Keyboard::KeyReleased { key, .. },
            ) if moves_focus(key) => {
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
            tips_seen: TipsOpened::default(),
            tip_yielded: None,
            inspect_control: true,
            inspect_focus: true,
            disabled: false,
            focused: true,
            now: Instant::now(),
            faded: RefCell::new(None),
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
}

impl<'a, Message: 'a> Effect<'a, Message> {
    /// Tells the host this tooltip is in that its tip is open: see
    /// [`tip_host`].
    fn claim_surface_tip(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let Some(tip) = self.tip.as_mut() else {
            return;
        };
        // A scrollable lays its content out where it would be unscrolled,
        // and surfaces are placed in the window's coordinates.
        let bounds = layout.bounds() - layout.virtual_offset();
        let pointer = tree.state.downcast_ref::<State>().tip_pointer;
        let (anchor, side) = match tip.placement {
            // Above the window's native child surfaces, a tip kept above
            // them opens below its control as any other does.
            TipPlacement::Below | TipPlacement::Above => (bounds, TipSide::Below),
            TipPlacement::Beside => {
                let level = pointer.map_or(bounds.center_y(), |pointer| bounds.y + pointer.y);
                (
                    Rectangle::new(Point::new(bounds.x, level), Size::new(bounds.width, 0.0)),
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
            Kind::FocusedKey => tree::Tag::of::<FocusedKeyTag>(),
            Kind::UnclaimedKey => tree::Tag::of::<UnclaimedKeyTag>(),
            Kind::ListRow | Kind::ListEntry => tree::Tag::of::<ListRowTag>(),
            Kind::TabHistory(_) => tree::Tag::of::<TabHistoryTag>(),
            Kind::Hover => tree::Tag::of::<HoverTag>(),
            Kind::Fade(_) => tree::Tag::of::<FadeTag>(),
            Kind::Tooltip => tree::Tag::of::<TooltipTag>(),
            Kind::DriveAnimation(_) => tree::Tag::of::<AnimationDriverTag>(),
            Kind::Opaque => tree::Tag::of::<OpaqueTag>(),
            Kind::Pressed { .. } => tree::Tag::of::<PressedTag>(),
            Kind::KeyboardModal => tree::Tag::of::<KeyboardModalTag>(),
            Kind::FocusScope { .. } => tree::Tag::of::<FocusScopeTag>(),
            Kind::SpacePresses => tree::Tag::of::<SpacePressesTag>(),
            Kind::ContextMenu => tree::Tag::of::<ContextMenuTag>(),
            Kind::RevealWidth { .. } => tree::Tag::of::<RevealWidthTag>(),
            Kind::NotesInput | Kind::WindowInput { .. } => tree::Tag::of::<NotesInputTag>(),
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
        if matches!(self.kind, Kind::Tooltip) {
            operation.custom(
                None,
                layout.bounds() - layout.virtual_offset(),
                tree.state.downcast_mut::<State>(),
            );
        }
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            effect_layout(self.kind, layout),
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
        if matches!(self.kind, Kind::NotesInput | Kind::WindowInput { .. }) {
            // Wherever the press lands: one outside still means the reader
            // has the pointer in hand.
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. }) => {
                    POINTER_PRESSED_LAST.set(true);
                    TAB_START.set(None);
                }
                // A reader back from another window starts afresh.
                Event::Window(window::Event::Unfocused) => TAB_START.set(None),
                // An assistive technology's action is no pointer's either:
                // its reader keeps their place as one on the keyboard does.
                Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed { .. })
                | Event::A11y(..) => {
                    POINTER_PRESSED_LAST.set(false);
                    if tab_step(event).is_none() && !is_modifier_press(event) {
                        TAB_START.set(None);
                    }
                }
                _ => {}
            }
        }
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
        if matches!(self.kind, Kind::FocusedKey)
            && let Some(on_key) = &self.on_focused_key
            && let Event::Keyboard(event) = event
        {
            if shell.is_event_captured() {
                return;
            }
            let mut focus = ChildFocus::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut focus,
            );
            if focus.0
                && let Some(message) = on_key(event)
            {
                shell.publish(message);
                shell.capture_event();
                return;
            }
        }
        if let Kind::KeyboardList(true) = self.kind
            && let Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                key: cosmic::iced::keyboard::Key::Named(key),
                modifiers,
                ..
            }) = event
            && modifiers.is_empty()
            && matches!(
                key,
                cosmic::iced::keyboard::key::Named::ArrowUp
                    | cosmic::iced::keyboard::key::Named::ArrowDown
                    | cosmic::iced::keyboard::key::Named::Home
                    | cosmic::iced::keyboard::key::Named::End
            )
        {
            let mut focus = ListFocus::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut focus,
            );
            if let Some(current) = focus.focused
                && (!focus.focused_entry || *key == cosmic::iced::keyboard::key::Named::ArrowDown)
            {
                use cosmic::iced::keyboard::key::Named;
                let target = match key {
                    Named::ArrowUp => current.saturating_sub(1),
                    Named::ArrowDown => (current + 1).min(focus.rows.len().saturating_sub(1)),
                    Named::Home => 0,
                    _ => focus.rows.len().saturating_sub(1),
                };
                let mut movement = MoveListFocus {
                    target,
                    index: 0,
                    active: None,
                    bounds: focus.rows[target],
                    keyed: (target != current).then(Instant::now),
                };
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut movement,
                );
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
                key: cosmic::iced::keyboard::Key::Named(key),
                modifiers,
                ..
            }) = event
            && match key {
                cosmic::iced::keyboard::key::Named::ContextMenu => modifiers.is_empty(),
                cosmic::iced::keyboard::key::Named::F10 => {
                    *modifiers == cosmic::iced::keyboard::Modifiers::SHIFT
                }
                _ => false,
            }
        {
            let mut focus = ChildFocus::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut focus,
            );
            if focus.0 {
                let at = mouse::Cursor::Available(layout.bounds().center());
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
                effect_layout(self.kind, layout),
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
                // Buttons here answer only Enter. Space, which every
                // toolkit also uses to press a focused button or tick a
                // checkbox, reaches them as Enter once no focused control,
                // such as a text field, has taken it as text.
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
            }
            return;
        }
        if matches!(self.kind, Kind::UnclaimedKey)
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
        // A popover overlay sees Tab before the window. Leave the opener
        // available unless the overlay claims the key or already has focus.
        if matches!(self.kind, Kind::NotesInput)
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
            && let Some(start) = TAB_START.take()
            && keyboard_nav
            && !shell.is_event_captured()
        {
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
            if let Some(target) = stops.target(backwards) {
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut FocusStop { target, index: 0 },
                );
                shell.request_redraw();
                shell.capture_event();
            }
            return;
        }
        if matches!(
            self.kind,
            Kind::TabHistory(_) | Kind::A11yTarget | Kind::NotesInput | Kind::WindowInput { .. }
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
                if let Some(deadline) = state.focus.opens_at().filter(|_| {
                    state.focused
                        && has_tip
                        && layout.bounds().intersects(viewport)
                        && (explains_disabled || !state.disabled)
                }) {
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
            effect_layout(self.kind, layout),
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
                        effect_layout(self.kind, layout),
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
                .interpolate(0.0, crate::design::HOVERED_TINT, state.now);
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
        let tip_open = tree.state.downcast_ref::<State>().tip_open && !surface_tip::hosted();
        if let Some(tip) = self.tip.as_mut().filter(|_| tip_open) {
            tip.ensure_initialized(&mut tree.children);
        }
        let (content_state, tip_state) = tree.children.split_at_mut(1);
        let child = self.content.as_widget_mut().overlay(
            &mut content_state[0],
            effect_layout(self.kind, layout),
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
            effect_layout(self.kind, layout),
            &tree.children[0],
            cursor,
        );
        if let Kind::Pressed { pressed, radio } = self.kind {
            use iced_accessibility::accesskit::{Role, Toggled};
            let is_button =
                |node: &iced_accessibility::A11yNode| node.node().role() == Role::Button;
            let nodes = if accessible.root().iter().any(is_button) {
                accessible.root_mut()
            } else {
                accessible.children_mut()
            };
            if let Some(button) = nodes.iter_mut().find(|node| is_button(node)) {
                if radio {
                    button.node_mut().set_role(Role::RadioButton);
                }
                button.node_mut().set_toggled(if pressed {
                    Toggled::True
                } else {
                    Toggled::False
                });
            }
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
            effect_layout(self.kind, layout),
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
            TipPlacement::Beside => {
                let leading = self.anchor.x - size.width - TIP_GAP;
                let x = if leading >= 0.0 {
                    leading
                } else {
                    self.anchor.x + self.anchor.width + TIP_GAP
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
                    color: fade(crate::design::component_rule(theme)),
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

struct FadedTheme {
    source: Theme,
    serialized: serde_json::Value,
    progress: f32,
    theme: Theme,
}

impl FadedTheme {
    fn new(source: &Theme) -> Self {
        Self {
            source: source.clone(),
            serialized: serde_json::to_value(source.cosmic())
                .expect("pinned COSMIC theme is serializable"),
            progress: 1.0,
            theme: source.clone(),
        }
    }

    fn at(&mut self, progress: f32) -> &Theme {
        if self.progress == progress {
            return &self.theme;
        }
        let source = self.source.cosmic();
        // Only the six surface containers are private in cosmic_theme::Theme.
        // Cache the source serialization, overwrite their colors from typed
        // originals, and deserialize by reference (no per-frame JSON clone).
        // ColorRepr explicitly accepts palette's floating-point RGBA variant;
        // hex serialization would quantize alpha to 8 bits on every frame.
        for (key, container) in [
            ("background", source.background(false)),
            ("primary", source.primary(false)),
            ("secondary", source.secondary(false)),
            ("transparent_background", source.background(true)),
            ("transparent_primary", source.primary(true)),
            ("transparent_secondary", source.secondary(true)),
        ] {
            set_container_colors(&mut self.serialized[key], container, progress);
        }
        let mut cosmic = cosmic::cosmic_theme::Theme::deserialize(&self.serialized)
            .expect("typed RGBA colors preserve the pinned COSMIC theme schema");
        // Public semantic colors can be adjusted directly without serializing,
        // parsing, or rounding their RGB components or original transparency.
        macro_rules! components {
            ($($field:ident),+ $(,)?) => {$(
                cosmic.$field = source.$field.clone();
                for color in component_colors(&mut cosmic.$field) { color.alpha *= progress; }
            )+};
        }
        components!(
            button,
            accent,
            success,
            destructive,
            warning,
            accent_button,
            success_button,
            destructive_button,
            warning_button,
            icon_button,
            link_button,
            list_button,
            text_button
        );
        cosmic.palette = source.palette.clone();
        macro_rules! palette_colors {
            ($($field:ident),+ $(,)?) => {$(cosmic.palette.$field.alpha *= progress;)+};
        }
        palette_colors!(
            bright_red,
            bright_green,
            bright_orange,
            gray_1,
            gray_2,
            neutral_0,
            neutral_1,
            neutral_2,
            neutral_3,
            neutral_4,
            neutral_5,
            neutral_6,
            neutral_7,
            neutral_8,
            neutral_9,
            neutral_10,
            accent_blue,
            accent_indigo,
            accent_purple,
            accent_pink,
            accent_red,
            accent_orange,
            accent_yellow,
            accent_green,
            accent_warm_grey,
            ext_warm_grey,
            ext_orange,
            ext_yellow,
            ext_blue,
            ext_purple,
            ext_pink,
            ext_indigo
        );
        cosmic.shade = source.shade;
        cosmic.shade.alpha *= progress;
        cosmic.accent_text = source.accent_text.map(|mut color| {
            color.alpha *= progress;
            color
        });
        cosmic.control_tint = source.control_tint;
        cosmic.text_tint = source.text_tint;
        self.theme = Theme {
            theme_type: cosmic::theme::ThemeType::Custom(Arc::new(cosmic)),
            ..self.source.clone()
        };
        self.progress = progress;
        &self.theme
    }
}

fn component_colors(component: &mut Component) -> [&mut Srgba; 12] {
    [
        &mut component.base,
        &mut component.hover,
        &mut component.pressed,
        &mut component.selected,
        &mut component.selected_text,
        &mut component.focus,
        &mut component.divider,
        &mut component.on,
        &mut component.disabled,
        &mut component.on_disabled,
        &mut component.border,
        &mut component.disabled_border,
    ]
}

fn set_container_colors(value: &mut serde_json::Value, source: &Container, progress: f32) {
    for (key, color) in [
        ("base", source.base),
        ("divider", source.divider),
        ("on", source.on),
        ("small_widget", source.small_widget),
    ] {
        set_color(&mut value[key], color, progress);
    }
    let component = &source.component;
    for (key, color) in [
        ("base", component.base),
        ("hover", component.hover),
        ("pressed", component.pressed),
        ("selected", component.selected),
        ("selected_text", component.selected_text),
        ("focus", component.focus),
        ("divider", component.divider),
        ("on", component.on),
        ("disabled", component.disabled),
        ("on_disabled", component.on_disabled),
        ("border", component.border),
        ("disabled_border", component.disabled_border),
    ] {
        set_color(&mut value["component"][key], color, progress);
    }
}

fn set_color(value: &mut serde_json::Value, source: Srgba, progress: f32) {
    if !value.is_object() {
        // Serialize the typed RGBA alternative once, not the hex-based theme
        // serializer. Subsequent frames replace only its numeric alpha.
        *value = serde_json::to_value(source).expect("palette RGBA is serializable");
    }
    value["alpha"] = (source.alpha * progress).into();
}

#[cfg(test)]
mod tests;
